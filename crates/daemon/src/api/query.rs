//! Spec 01, The API: the query string of a cursor-paginated list.

use std::str::FromStr;

use tender_node::CursorError;

use super::problem::{HttpProblem, Problem};

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub(super) enum QueryError {
    #[error("query parameter {name:?} appears more than once")]
    DuplicateParameter { name: String },
    #[error(transparent)]
    InvalidCursor(CursorError),
    #[error("query string {query:?} is malformed")]
    Malformed { query: String },
    #[error("unknown query parameter {name:?}")]
    UnknownParameter { name: String },
}

fn percent_decode(raw: &str) -> Option<String> {
    let hex = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut bytes = raw.bytes();
    let mut out = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = hex(bytes.next()?)?;
            let lo = hex(bytes.next()?)?;
            out.push((hi << 4) | lo);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// The one optional `cursor` a list route takes.
pub(super) fn parse_cursor_query<C: FromStr<Err = CursorError>>(
    query: Option<&str>,
) -> Result<Option<C>, QueryError> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    let mut cursor = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            return Err(QueryError::Malformed {
                query: query.to_string(),
            });
        }
        let (raw_key, raw_value) = pair.split_once('=').ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        let key = percent_decode(raw_key).ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        let value = percent_decode(raw_value).ok_or_else(|| QueryError::Malformed {
            query: query.to_string(),
        })?;
        if key != "cursor" {
            return Err(QueryError::UnknownParameter { name: key });
        }
        if cursor.is_some() {
            return Err(QueryError::DuplicateParameter { name: key });
        }
        cursor = Some(value.parse::<C>().map_err(QueryError::InvalidCursor)?);
    }
    Ok(cursor)
}

pub(super) fn query_problem(error: QueryError) -> Problem {
    match error {
        other @ (QueryError::DuplicateParameter { .. }
        | QueryError::Malformed { .. }
        | QueryError::UnknownParameter { .. }) => {
            Problem::http_because(HttpProblem::MalformedQuery, &other)
        }
        QueryError::InvalidCursor(source) => {
            Problem::http_because(HttpProblem::InvalidCursor, &source)
        }
    }
}
