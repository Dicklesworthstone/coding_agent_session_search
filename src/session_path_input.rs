//! Admission for the newline-delimited session scope shared by search and pack.

use std::collections::HashSet;
use std::io::{self, BufRead, Read};
use std::time::Instant;

// A physical line may contain a Windows extended-length Unicode path. Bound
// both path bytes and set entries: many tiny paths can outgrow a byte cap.
const MAX_RECORD_BYTES: usize = 128 * 1024;
const MAX_PATHS: usize = 65_536;
const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn read_scope(
    reader: impl BufRead,
    deadline: Option<Instant>,
) -> io::Result<HashSet<String>> {
    parse(
        reader,
        deadline,
        MAX_RECORD_BYTES,
        MAX_PATHS,
        MAX_PATH_BYTES,
    )
}

fn parse(
    mut reader: impl BufRead,
    deadline: Option<Instant>,
    max_record_bytes: usize,
    max_paths: usize,
    max_path_bytes: usize,
) -> io::Result<HashSet<String>> {
    let mut paths = HashSet::new();
    let mut path_bytes = 0;
    let mut line = Vec::new();
    loop {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        line.clear();
        // Bound allocation before looking for LF. A producer need not send a
        // newline (or close its pipe) for an oversized record to be rejected.
        let count = reader
            .by_ref()
            .take(max_record_bytes as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(paths);
        }
        if count > max_record_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("session scope record exceeds {max_record_bytes} bytes"),
            ));
        }
        let path = std::str::from_utf8(&line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .trim();
        if path.is_empty() || path.starts_with('#') || paths.contains(path) {
            continue;
        }
        if paths.len() >= max_paths || path.len() > max_path_bytes - path_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "session scope exceeds {max_paths} distinct paths or {max_path_bytes} total path bytes; narrow the input"
                ),
            ));
        }
        path_bytes += path.len();
        paths.insert(path.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scope_counts_only_distinct_trimmed_utf8_paths() {
        let input = " \r\n# skip\r\n /a \r\n/ñ\n/a";
        let expected = HashSet::from(["/a".to_owned(), "/ñ".to_owned()]);
        assert_eq!(read_scope(input.as_bytes(), None).unwrap(), expected);
        assert_eq!(parse(input.as_bytes(), None, 8, 2, 5).unwrap(), expected);
        assert!(
            parse(b" # only \n".as_slice(), None, 9, 0, 0)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn oversized_or_invalid_scope_never_returns_an_admitted_prefix() {
        for (input, record_limit, path_limit, byte_limit) in [
            (b"a\nbbbb".as_slice(), 3, 5, 10),
            (b"a\nb", 3, 1, 10),
            (b"a\nbc", 3, 5, 2),
            (b"a\n\xff", 3, 5, 10),
        ] {
            let error = parse(input, None, record_limit, path_limit, byte_limit).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn unterminated_input_is_rejected_before_reading_the_whole_record() {
        let bytes = [b'x'; 1024];
        let mut input = Cursor::new(bytes);
        assert!(parse(&mut input, None, 5, 5, 5).is_err());
        assert_eq!(input.position(), 6);
    }

    #[test]
    fn expired_scope_budget_stops_before_reading() {
        let mut input = Cursor::new(b"one\ntwo");
        let error = parse(&mut input, Some(Instant::now()), 5, 5, 10).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(input.position(), 0);
    }
}
