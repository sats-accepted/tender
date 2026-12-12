//! Spec 01, The API: a stream of Server-Sent Events, parsed as the HTML Living Standard's
//! "Server-sent events" interprets an event stream.

use std::fmt;

/// How long a line, or an event's data, may grow before the stream is refused.
pub const MAX_LEN: usize = 1 << 20;

/// One event: its type, `message` unless the stream named one, and its data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub kind: String,
    pub data: String,
}

/// The stream holds a line, or an event's data, longer than [`MAX_LEN`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TooLong;

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the event stream holds a line or an event longer than {MAX_LEN} bytes"
        )
    }
}

impl std::error::Error for TooLong {}

/// Parses an event stream as its bytes arrive, in pieces of any size.
#[derive(Debug, Default)]
pub struct Parser {
    /// Bytes of a line not yet ended.
    line: Vec<u8>,
    /// The byte before was a carriage return, so a line feed now ends no line.
    after_cr: bool,
    /// A line has ended, so a byte order mark is no longer the stream's first character.
    started: bool,
    /// The event type buffer: empty until a field names a type.
    kind: String,
    data: Option<String>,
}

impl Parser {
    /// The events `bytes` completes, in order.
    ///
    /// # Errors
    ///
    /// A line, or an event's data, grows longer than [`MAX_LEN`].
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>, TooLong> {
        let mut events = Vec::new();
        for &byte in bytes {
            match byte {
                b'\n' if self.after_cr => self.after_cr = false,
                b'\n' | b'\r' => {
                    self.after_cr = byte == b'\r';
                    events.extend(self.line_ended()?);
                    self.line.clear();
                }
                byte => {
                    self.after_cr = false;
                    if self.line.len() == MAX_LEN {
                        return Err(TooLong);
                    }
                    self.line.push(byte);
                }
            }
        }
        Ok(events)
    }

    /// What the ended line does: a blank one dispatches the event it ends, if it has data.
    fn line_ended(&mut self) -> Result<Option<Event>, TooLong> {
        let decoded = String::from_utf8_lossy(&self.line);
        // One leading byte order mark is ignored.
        let line = if self.started {
            &decoded
        } else {
            decoded.strip_prefix('\u{feff}').unwrap_or(&decoded)
        };
        self.started = true;
        if line.is_empty() {
            let kind = std::mem::take(&mut self.kind);
            return Ok(self.data.take().map(|data| Event {
                kind: if kind.is_empty() {
                    "message".to_string()
                } else {
                    kind
                },
                data,
            }));
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = line.split_once(':').map_or((line, ""), |(field, value)| {
            (field, value.strip_prefix(' ').unwrap_or(value))
        });
        match field {
            "data" => {
                // Lines of data join with line feeds.
                let data = match self.data.take() {
                    Some(data) => data + "\n" + value,
                    None => value.to_string(),
                };
                if data.len() > MAX_LEN {
                    return Err(TooLong);
                }
                self.data = Some(data);
            }
            "event" => self.kind = value.to_string(),
            // `id` and `retry` mean nothing to a client that does not reconnect on its own.
            _ => {}
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use proptest::prelude::*;

    use super::*;

    fn event(kind: &str, data: &str) -> Event {
        Event {
            kind: kind.to_string(),
            data: data.to_string(),
        }
    }

    fn parsed(stream: &[u8]) -> Vec<Event> {
        Parser::default().push(stream).unwrap()
    }

    #[test]
    fn an_event_is_its_type_and_data_ended_by_a_blank_line() {
        assert_eq!(
            parsed(b"event: invoice_paid\ndata: {\"path\":\"/invoices/07\"}\n\n"),
            [event("invoice_paid", "{\"path\":\"/invoices/07\"}")]
        );
    }

    #[test]
    fn an_event_may_arrive_in_pieces_split_anywhere() {
        let stream = "event: a\r\ndata: é\r\n\r\nevent: b\rdata: y\r\r".as_bytes();
        let mut parser = Parser::default();
        let events: Vec<Event> = stream
            .iter()
            .flat_map(|byte| parser.push(std::slice::from_ref(byte)).unwrap())
            .collect();
        assert_eq!(events, [event("a", "é"), event("b", "y")]);
    }

    #[test]
    fn comments_and_events_with_no_data_dispatch_nothing() {
        assert_eq!(parsed(b":keep-alive\n\nevent: lone\n\n"), []);
    }

    #[test]
    fn lines_of_data_join_and_an_untyped_event_is_a_message() {
        assert_eq!(
            parsed(b"data: one\ndata:two\n\n"),
            [event("message", "one\ntwo")]
        );
    }

    #[test]
    fn an_empty_type_is_a_message() {
        assert_eq!(parsed(b"event:\ndata: x\n\n"), [event("message", "x")]);
    }

    #[test]
    fn a_value_loses_one_leading_space_only() {
        assert_eq!(parsed(b"data:  x\n\n"), [event("message", " x")]);
    }

    #[test]
    fn a_field_with_no_colon_and_the_ids_and_retries_change_nothing() {
        assert_eq!(
            parsed(b"id: 7\nretry: 10\nevent\ndata\n\n"),
            [event("message", "")]
        );
    }

    #[test]
    fn a_leading_byte_order_mark_is_ignored() {
        assert_eq!(
            parsed("\u{feff}event: a\ndata: x\n\n".as_bytes()),
            [event("a", "x")]
        );
    }

    #[test]
    fn a_line_that_never_ends_is_refused() {
        let mut parser = Parser::default();
        assert_eq!(parser.push(&vec![b'x'; MAX_LEN + 1]), Err(TooLong));
    }

    /// Lines of the fields and values a stream holds, each ended any of the three ways.
    fn any_stream() -> impl Strategy<Value = Vec<u8>> {
        let field = prop_oneof![
            Just(""),
            Just(":"),
            Just("data"),
            Just("data:"),
            Just("data: "),
            Just("event:"),
            Just("event: "),
            Just("id: "),
        ];
        let end = prop_oneof![Just("\n"), Just("\r"), Just("\r\n")];
        let line = (field, "[a-zé: \u{feff}]{0,4}", end)
            .prop_map(|(field, value, end)| format!("{field}{value}{end}"));
        proptest::collection::vec(line, 0..12).prop_map(|lines| lines.concat().into_bytes())
    }

    proptest! {
        #[test]
        fn a_stream_parses_the_same_however_its_bytes_arrive(
            stream in prop_oneof![any_stream(), proptest::collection::vec(any::<u8>(), 0..256)],
            cuts in proptest::collection::vec(any::<proptest::sample::Index>(), 0..8),
        ) {
            let whole = Parser::default().push(&stream);
            let mut bounds: Vec<usize> =
                cuts.iter().map(|cut| cut.index(stream.len() + 1)).collect();
            bounds.extend([0, stream.len()]);
            bounds.sort_unstable();
            let mut parser = Parser::default();
            let pieces: Result<Vec<Vec<Event>>, TooLong> = bounds
                .windows(2)
                .map(|piece| parser.push(&stream[piece[0]..piece[1]]))
                .collect();
            prop_assert_eq!(pieces.map(|events| events.concat()), whole);
        }

        #[test]
        fn written_events_parse_back_whichever_line_ending_the_stream_uses(
            events in proptest::collection::vec(
                ("[a-z_]{1,12}", proptest::collection::vec("[^\r\n]{0,8}", 1..4)),
                0..4,
            ),
            end in prop_oneof![Just("\n"), Just("\r"), Just("\r\n")],
        ) {
            let stream = events.iter().fold(String::new(), |stream, (kind, lines)| {
                let event = lines.iter().fold(format!("event: {kind}{end}"), |mut event, line| {
                    write!(event, "data: {line}{end}").unwrap();
                    event
                });
                stream + &event + end
            });
            let expected: Vec<_> = events
                .iter()
                .map(|(kind, lines)| event(kind, &lines.join("\n")))
                .collect();
            prop_assert_eq!(parsed(stream.as_bytes()), expected);
        }
    }
}
