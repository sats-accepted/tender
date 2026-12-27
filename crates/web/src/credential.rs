//! Spec 01, The web bridge: the credentials of a run, held only in memory. A link's code
//! opens one session, once, within 60 s; a session holds a token and a response key; a
//! ticket opens one event stream within 30 s. Every lookup compares in constant time with
//! every entry of its kind.

use std::fmt;
use std::time::{Duration, Instant};

use subtle::{Choice, ConditionallySelectable, ConstantTimeEq};

use crate::admit::{Config, Refusal};
use crate::hex;
use crate::mac::sealed::KeyBytes;
use crate::mac::{MacKey, link_id};

/// How long after printing a link's code can open a session.
pub const LINK_LIFETIME: Duration = Duration::from_secs(60);
/// The most unused links a run holds at once.
pub const MAX_UNUSED_LINKS: usize = 16;
/// How long after issue a ticket can open an event stream.
pub const TICKET_LIFETIME: Duration = Duration::from_secs(30);

/// 32 bytes the shell drew from the OS CSPRNG for one new credential.
pub struct Fresh(pub [u8; 32]);

impl fmt::Debug for Fresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Fresh(<redacted>)")
    }
}

macro_rules! secret {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name([u8; 32]);

        impl $name {
            pub(crate) fn new(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            fn bytes(&self) -> &[u8; 32] {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(<redacted>)"))
            }
        }

        #[cfg(test)]
        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                bool::from(self.0.ct_eq(&other.0))
            }
        }
    };
}

secret!(
    /// A link's code: typed into the page, it keys the HMAC of the exchange's answer.
    Code
);
secret!(
    /// What a page presents for a link: the SHA-256 that [`link_id`] takes of its origin and code.
    LinkId
);
secret!(
    /// A session's key for the HMAC of every answer to it.
    ResponseKey
);
secret!(
    /// An event ticket, presented once in the query of `/api/events`.
    Ticket
);
secret!(
    /// A session's bearer token.
    Token
);

macro_rules! from_hex {
    ($($name:ident),*) => {$(
        impl $name {
            /// The value `text` names, when it is exactly 64 lowercase hex digits.
            pub(crate) fn from_hex(text: &[u8]) -> Option<Self> {
                hex::decode(text).map(Self)
            }
        }
    )*};
}

macro_rules! expose_hex {
    ($($name:ident),*) => {$(
        impl $name {
            /// The secret as 64 lowercase hex digits, for the one place it goes on the wire.
            fn expose_hex(&self) -> String {
                hex::encode(&self.0)
            }

            #[cfg(test)]
            pub(crate) fn expose_hex_for_test(&self) -> String {
                self.expose_hex()
            }
        }
    )*};
}

from_hex!(LinkId, Ticket, Token);
expose_hex!(Code, ResponseKey, Ticket, Token);

/// A body that carries credentials, for the one place it goes on the wire.
pub struct SecretBody(Vec<u8>);

impl SecretBody {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SecretBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBody(<redacted>)")
    }
}

impl KeyBytes for Code {
    fn key_bytes(&self) -> &[u8; 32] {
        self.bytes()
    }
}

impl MacKey for Code {}

impl KeyBytes for ResponseKey {
    fn key_bytes(&self) -> &[u8; 32] {
        self.bytes()
    }
}

impl MacKey for ResponseKey {}

/// A link's number within the run, from 1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkNumber(u64);

/// A session's number within the run, from 1.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SessionNumber(u64);

#[cfg(test)]
impl SessionNumber {
    pub(crate) fn for_test(number: u64) -> Self {
        Self(number)
    }
}

impl fmt::Display for LinkNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for SessionNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A line the bridge prints on stderr; it holds no credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notice {
    LinkPrinted {
        link: LinkNumber,
    },
    /// Presenting the link again closed its session, which was still open.
    LinkReused {
        link: LinkNumber,
        session: SessionNumber,
    },
    SessionOpened {
        link: LinkNumber,
        session: SessionNumber,
    },
    TooManyLinks,
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LinkPrinted { link } => write!(
                f,
                "code {link}, single use, valid {} s:",
                LINK_LIFETIME.as_secs()
            ),
            Self::LinkReused { link, session } => {
                write!(f, "code {link} used again; session {session} closed")
            }
            Self::SessionOpened { link, session } => {
                write!(f, "code {link} opened session {session}")
            }
            Self::TooManyLinks => f.write_str("too many unused codes; wait for one to expire"),
        }
    }
}

/// A link the run printed: its notice for stderr, then the link for stdout.
#[derive(Debug)]
pub struct Printed {
    pub notice: Notice,
    pub code: Code,
}

impl Printed {
    /// Its two lines on stdout, each ended: the page's address, then the code to enter there.
    pub fn lines(&self, config: &Config) -> String {
        format!("{}/\nCode: {}\n", config.origin(), self.code.expose_hex())
    }
}

/// Enter was pressed with [`MAX_UNUSED_LINKS`] unused links live.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TooManyLinks;

impl TooManyLinks {
    pub fn notice(self) -> Notice {
        Notice::TooManyLinks
    }
}

/// The answer to an exchange.
#[derive(Debug)]
pub enum Exchanged {
    /// A `200` with `{"token","key","can_send"}`, signed under `code`.
    Opened {
        code: Code,
        body: SecretBody,
        notice: Notice,
    },
    Refused(NotOpened),
}

/// An exchange that opened no session, answered with its [`NotOpened::refusal`].
#[derive(Debug)]
pub enum NotOpened {
    /// Unsigned: the run never printed the code, or forgot it unused.
    Unknown,
    /// Signed under `code`.
    Used {
        code: Code,
        /// The session presenting the code closed, if it was still open.
        closed: Option<Closed>,
    },
}

/// A session a link's reuse closed: its streams end, and its notice is said.
#[derive(Debug)]
pub struct Closed {
    pub session: SessionNumber,
    pub notice: Notice,
}

impl NotOpened {
    pub fn refusal(&self) -> Refusal {
        match self {
            Self::Unknown => Refusal::LinkUnknown,
            Self::Used { .. } => Refusal::LinkUsed,
        }
    }
}

/// A session found for a request: which one, and its key.
#[derive(Clone, Debug)]
pub struct Found {
    pub session: SessionNumber,
    pub key: ResponseKey,
}

#[derive(Debug)]
enum LinkState {
    Unused,
    Used(SessionNumber),
}

#[derive(Debug)]
struct Link {
    number: LinkNumber,
    id: LinkId,
    code: Code,
    printed: Instant,
    state: LinkState,
}

#[derive(Debug)]
struct Session {
    number: SessionNumber,
    token: Token,
    key: ResponseKey,
}

#[derive(Debug)]
struct Issued {
    ticket: Ticket,
    session: SessionNumber,
    at: Instant,
}

/// The credentials of one run.
#[derive(Debug, Default)]
pub struct Credentials {
    links: Vec<Link>,
    printed: u64,
    sessions: Vec<Session>,
    opened: u64,
    tickets: Vec<Issued>,
}

/// The index of the one entry whose secret is `presented`, comparing with every entry and
/// never stopping early. Which entry matched is not secret: it names what was presented.
fn find<T>(entries: &[T], secret: impl Fn(&T) -> &[u8; 32], presented: &[u8; 32]) -> Option<usize> {
    let (found, index) = entries.iter().zip(0_u64..).fold(
        (Choice::from(0), 0_u64),
        |(found, index), (entry, at)| {
            let hit = secret(entry).ct_eq(presented);
            (found | hit, u64::conditional_select(&index, &at, hit))
        },
    );
    bool::from(found)
        .then(|| usize::try_from(index).ok())
        .flatten()
}

impl Credentials {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets unused links and tickets past their lifetime.
    fn prune(&mut self, now: Instant) {
        self.links.retain(|link| {
            matches!(link.state, LinkState::Used(_))
                || now.saturating_duration_since(link.printed) < LINK_LIFETIME
        });
        self.tickets
            .retain(|issued| now.saturating_duration_since(issued.at) < TICKET_LIFETIME);
    }

    /// Prints a new link with `code` for the page at `config`'s origin, unless [`MAX_UNUSED_LINKS`] unused ones are live.
    ///
    /// # Errors
    ///
    /// [`MAX_UNUSED_LINKS`] unused links are live.
    pub fn print_link(
        &mut self,
        config: &Config,
        now: Instant,
        Fresh(code): Fresh,
    ) -> Result<Printed, TooManyLinks> {
        self.prune(now);
        let unused = self
            .links
            .iter()
            .filter(|link| matches!(link.state, LinkState::Unused))
            .count();
        if unused >= MAX_UNUSED_LINKS {
            return Err(TooManyLinks);
        }
        self.printed = self.printed.saturating_add(1);
        let number = LinkNumber(self.printed);
        let code = Code::new(code);
        self.links.push(Link {
            number,
            id: link_id(config, &code),
            code: code.clone(),
            printed: now,
            state: LinkState::Unused,
        });
        Ok(Printed {
            notice: Notice::LinkPrinted { link: number },
            code,
        })
    }

    /// Exchanges the link `id` names for a session of `token` and `key`; a used one closes it.
    pub fn exchange(
        &mut self,
        config: &Config,
        id: &LinkId,
        now: Instant,
        Fresh(token): Fresh,
        Fresh(key): Fresh,
    ) -> Exchanged {
        self.prune(now);
        let Some(link) = find(&self.links, |link| link.id.bytes(), id.bytes())
            .and_then(|index| self.links.get_mut(index))
        else {
            return Exchanged::Refused(NotOpened::Unknown);
        };
        match link.state {
            LinkState::Unused => {
                self.opened = self.opened.saturating_add(1);
                let session = SessionNumber(self.opened);
                link.state = LinkState::Used(session);
                let notice = Notice::SessionOpened {
                    link: link.number,
                    session,
                };
                let code = link.code.clone();
                let (token, key) = (Token::new(token), ResponseKey::new(key));
                let body = SecretBody(
                    format!(
                        r#"{{"token":"{}","key":"{}","can_send":{}}}"#,
                        token.expose_hex(),
                        key.expose_hex(),
                        config.allow_send()
                    )
                    .into_bytes(),
                );
                self.sessions.push(Session {
                    number: session,
                    token,
                    key,
                });
                Exchanged::Opened { code, body, notice }
            }
            LinkState::Used(session) => {
                let (number, code) = (link.number, link.code.clone());
                let closed = self.close(session).then_some(Closed {
                    session,
                    notice: Notice::LinkReused {
                        link: number,
                        session,
                    },
                });
                Exchanged::Refused(NotOpened::Used { code, closed })
            }
        }
    }

    /// Closes `session` and drops its tickets; whether it was open.
    fn close(&mut self, session: SessionNumber) -> bool {
        let open = self.sessions.len();
        self.sessions.retain(|entry| entry.number != session);
        self.tickets.retain(|issued| issued.session != session);
        self.sessions.len() < open
    }

    /// The open session whose token is `token`.
    pub(crate) fn session(&self, token: &Token) -> Option<Found> {
        find(
            &self.sessions,
            |session| session.token.bytes(),
            token.bytes(),
        )
        .and_then(|index| self.sessions.get(index))
        .map(|session| Found {
            session: session.number,
            key: session.key.clone(),
        })
    }

    /// Whether `session` is open: a stream admitted for it may have been closed since.
    pub fn is_open(&self, session: SessionNumber) -> bool {
        self.sessions.iter().any(|entry| entry.number == session)
    }

    /// Issues `ticket` to `session`, if it is still open, as the body that answers it.
    pub(crate) fn ticket(
        &mut self,
        session: SessionNumber,
        now: Instant,
        Fresh(ticket): Fresh,
    ) -> Option<SecretBody> {
        self.prune(now);
        self.is_open(session).then(|| {
            let ticket = Ticket::new(ticket);
            let body =
                SecretBody(format!(r#"{{"ticket":"{}"}}"#, ticket.expose_hex()).into_bytes());
            self.tickets.push(Issued {
                ticket,
                session,
                at: now,
            });
            body
        })
    }

    /// Whether `ticket` is live, without spending it.
    pub(crate) fn ticket_index(&self, ticket: &Ticket) -> Option<usize> {
        find(
            &self.tickets,
            |issued| issued.ticket.bytes(),
            ticket.bytes(),
        )
    }

    /// Spends the ticket at `index` that [`Self::ticket_index`] found; its session.
    pub(crate) fn redeem(&mut self, index: usize) -> Option<SessionNumber> {
        (index < self.tickets.len()).then(|| self.tickets.swap_remove(index).session)
    }

    pub(crate) fn forget_expired(&mut self, now: Instant) {
        self.prune(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(byte: u8) -> Fresh {
        Fresh([byte; 32])
    }

    fn secs(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    fn config() -> Config {
        Config::new(8080, false, &[]).unwrap()
    }

    /// A run with one printed link of code `[1; 32]`, at `start`.
    fn printed(start: Instant) -> (Credentials, LinkId) {
        let mut credentials = Credentials::new();
        let printed = credentials.print_link(&config(), start, fresh(1)).unwrap();
        (credentials, link_id(&config(), &printed.code))
    }

    #[test]
    fn a_printed_link_numbers_itself_and_keeps_its_code_off_the_address() {
        let mut credentials = Credentials::new();
        let start = Instant::now();
        let first = credentials
            .print_link(&config(), start, fresh(0xab))
            .unwrap();
        let second = credentials
            .print_link(&config(), start, fresh(0xcd))
            .unwrap();
        assert_eq!(first.notice.to_string(), "code 1, single use, valid 60 s:");
        assert_eq!(second.notice.to_string(), "code 2, single use, valid 60 s:");
        assert_eq!(
            first.lines(&config()),
            format!("http://127.0.0.1:8080/\nCode: {}\n", "ab".repeat(32))
        );
    }

    #[test]
    fn an_id_computed_for_another_origin_is_unknown_and_leaves_the_code_unused() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        let elsewhere = link_id(&Config::new(8081, false, &[]).unwrap(), &Code::new([1; 32]));
        let Exchanged::Refused(refused) =
            credentials.exchange(&config(), &elsewhere, start, fresh(3), fresh(4))
        else {
            panic!("opened");
        };
        assert!(matches!(refused, NotOpened::Unknown));
        assert!(matches!(
            credentials.exchange(&config(), &id, start, fresh(5), fresh(6)),
            Exchanged::Opened { .. }
        ));
    }

    #[test]
    fn an_id_that_matches_no_code_is_unknown() {
        let start = Instant::now();
        let (mut credentials, _) = printed(start);
        let other = link_id(&config(), &Code::new([2; 32]));
        let Exchanged::Refused(unknown) =
            credentials.exchange(&config(), &other, start, fresh(3), fresh(4))
        else {
            panic!("opened");
        };
        assert!(matches!(unknown, NotOpened::Unknown));
        assert_eq!(unknown.refusal(), Refusal::LinkUnknown);
    }

    #[test]
    fn a_code_opens_a_session_at_59_s_and_is_forgotten_unused_at_60_s() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        let Exchanged::Opened { code, body, notice } =
            credentials.exchange(&config(), &id, secs(start, 59), fresh(3), fresh(4))
        else {
            panic!("not opened");
        };
        assert_eq!(code, Code::new([1; 32]));
        assert_eq!(
            body.as_bytes(),
            format!(
                r#"{{"token":"{}","key":"{}","can_send":false}}"#,
                "03".repeat(32),
                "04".repeat(32)
            )
            .as_bytes()
        );
        assert_eq!(notice.to_string(), "code 1 opened session 1");
        let found = credentials.session(&Token::new([3; 32])).unwrap();
        assert_eq!(found.key, ResponseKey::new([4; 32]));
        assert!(credentials.is_open(found.session));

        let (mut credentials, id) = printed(start);
        assert!(matches!(
            credentials.exchange(&config(), &id, secs(start, 60), fresh(3), fresh(4)),
            Exchanged::Refused(NotOpened::Unknown)
        ));
    }

    #[test]
    fn a_code_used_at_59_s_and_presented_at_61_s_is_used_and_closes_its_session() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        credentials.exchange(&config(), &id, secs(start, 59), fresh(3), fresh(4));
        let token = Token::new([3; 32]);
        credentials.ticket(SessionNumber(1), secs(start, 60), fresh(5));
        let Exchanged::Refused(used) =
            credentials.exchange(&config(), &id, secs(start, 61), fresh(6), fresh(7))
        else {
            panic!("opened");
        };
        assert_eq!(used.refusal(), Refusal::LinkUsed);
        let NotOpened::Used {
            code,
            closed: Some(Closed { session, notice }),
        } = used
        else {
            panic!("not used, or closed nothing");
        };
        assert_eq!(code, Code::new([1; 32]));
        assert_eq!(session, SessionNumber(1));
        assert_eq!(notice.to_string(), "code 1 used again; session 1 closed");
        assert!(credentials.session(&token).is_none());
        assert_eq!(credentials.ticket_index(&Ticket::new([5; 32])), None);
    }

    #[test]
    fn a_used_code_whose_session_is_closed_is_used_and_closes_nothing() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        credentials.exchange(&config(), &id, start, fresh(3), fresh(4));
        credentials.exchange(&config(), &id, start, fresh(5), fresh(6));
        assert!(matches!(
            credentials.exchange(&config(), &id, secs(start, 3_600), fresh(7), fresh(8)),
            Exchanged::Refused(NotOpened::Used { closed: None, .. })
        ));
    }

    #[test]
    fn a_17th_unused_link_is_refused_until_one_expires_or_is_used() {
        let start = Instant::now();
        let mut credentials = Credentials::new();
        let ids: Vec<LinkId> = (0..16)
            .map(|byte| {
                link_id(
                    &config(),
                    &credentials
                        .print_link(&config(), start, fresh(byte))
                        .unwrap()
                        .code,
                )
            })
            .collect();
        let refused = credentials
            .print_link(&config(), start, fresh(16))
            .unwrap_err();
        assert_eq!(
            refused.notice().to_string(),
            "too many unused codes; wait for one to expire"
        );
        credentials.exchange(&config(), &ids[0], start, fresh(100), fresh(101));
        assert!(credentials.print_link(&config(), start, fresh(17)).is_ok());
        assert_eq!(
            credentials
                .print_link(&config(), start, fresh(18))
                .unwrap_err(),
            TooManyLinks
        );
        assert!(
            credentials
                .print_link(&config(), secs(start, 60), fresh(19))
                .is_ok()
        );
    }

    #[test]
    fn a_ticket_expires_at_30_s_and_a_spent_one_is_gone() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        credentials.exchange(&config(), &id, start, fresh(3), fresh(4));
        let body = credentials
            .ticket(SessionNumber(1), start, fresh(5))
            .unwrap();
        assert_eq!(
            body.as_bytes(),
            format!(r#"{{"ticket":"{}"}}"#, "05".repeat(32)).as_bytes()
        );
        let ticket = Ticket::new([5; 32]);
        credentials.forget_expired(secs(start, 29));
        let index = credentials.ticket_index(&ticket).unwrap();
        assert_eq!(credentials.redeem(index), Some(SessionNumber(1)));
        assert_eq!(credentials.ticket_index(&ticket), None);

        credentials
            .ticket(SessionNumber(1), start, fresh(6))
            .unwrap();
        let late = Ticket::new([6; 32]);
        credentials.forget_expired(secs(start, 30));
        assert_eq!(credentials.ticket_index(&late), None);
        assert!(credentials.tickets.is_empty());
    }

    #[test]
    fn a_closed_session_gets_no_ticket() {
        let mut credentials = Credentials::new();
        assert!(
            credentials
                .ticket(SessionNumber(1), Instant::now(), fresh(5))
                .is_none()
        );
    }

    #[test]
    fn one_runs_token_is_refused_by_another() {
        let start = Instant::now();
        let (mut first, first_id) = printed(start);
        let (mut second, second_id) = printed(start);
        first.exchange(&config(), &first_id, start, fresh(3), fresh(4));
        second.exchange(&config(), &second_id, start, fresh(5), fresh(6));
        assert!(second.session(&Token::new([3; 32])).is_none());
        assert!(first.session(&Token::new([3; 32])).is_some());
    }

    #[test]
    fn the_lookup_finds_the_one_entry_wherever_it_sits() {
        let entries: Vec<[u8; 32]> = (0..5).map(|byte| [byte; 32]).collect();
        let at = |presented: u8| find(&entries, |entry| entry, &[presented; 32]);
        assert_eq!(at(0), Some(0));
        assert_eq!(at(4), Some(4));
        assert_eq!(at(9), None);
        assert_eq!(find(&[] as &[[u8; 32]], |entry| entry, &[0; 32]), None);
    }

    #[test]
    fn no_credential_prints_itself_in_debug() {
        let start = Instant::now();
        let (mut credentials, id) = printed(start);
        let opened = credentials.exchange(&config(), &id, start, fresh(0xee), fresh(0xdd));
        let ticket = credentials.ticket(SessionNumber(1), start, fresh(0xcc));
        let debug = format!(
            "{credentials:?} {id:?} {:?} {opened:?} {ticket:?}",
            fresh(0xbb)
        );
        for byte in ["01", "ee", "dd", "cc", "bb"] {
            assert!(!debug.contains(&byte.repeat(32)), "{debug}");
        }
        assert!(!debug.contains("[1, 1, 1"), "{debug}");
    }
}
