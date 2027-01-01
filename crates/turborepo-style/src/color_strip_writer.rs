use std::io::{self, Write};

const ESC: u8 = 0x1b;

/// A held sequence longer than this isn't a real color code, so it's written
/// as is. Keeps the carried-over bytes small.
const MAX_SGR_LEN: usize = 64;

/// Removes color codes (SGR sequences such as `ESC[31m` or `ESC[38:2:1:2:3m`)
/// from task output when the user disabled color. Other escape sequences,
/// like cursor movement, pass through so progress redraws keep working.
///
/// Output arrives in arbitrary chunks, so a color code split across writes is
/// held until the write that completes it. A held prefix still unfinished when
/// the writer drops is written unchanged.
pub struct ColorStripWriter<W: Write> {
    inner: W,
    strip: bool,
    pending: Vec<u8>,
}

impl<W: Write> ColorStripWriter<W> {
    pub fn new(inner: W, strip: bool) -> Self {
        Self {
            inner,
            strip,
            pending: Vec::new(),
        }
    }
}

enum Sgr {
    /// A complete color code of this many bytes.
    Complete(usize),
    /// Could still become a color code once more bytes arrive.
    Incomplete,
    /// Some other escape sequence, written unchanged.
    Other,
}

/// `bytes` starts with `ESC`.
fn parse_sgr(bytes: &[u8]) -> Sgr {
    match bytes.get(1) {
        None => return Sgr::Incomplete,
        Some(b'[') => {}
        Some(_) => return Sgr::Other,
    }
    for (index, byte) in bytes.iter().enumerate().skip(2) {
        match byte {
            b'0'..=b'9' | b';' | b':' if index < MAX_SGR_LEN => {}
            b'm' => return Sgr::Complete(index + 1),
            _ => return Sgr::Other,
        }
    }
    Sgr::Incomplete
}

impl<W: Write> Write for ColorStripWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.strip {
            return self.inner.write(buf);
        }

        let joined;
        let input = if self.pending.is_empty() {
            buf
        } else {
            joined = [std::mem::take(&mut self.pending).as_slice(), buf].concat();
            &joined
        };

        let mut output = Vec::with_capacity(input.len());
        let mut rest = input;
        while let Some(start) = rest.iter().position(|&byte| byte == ESC) {
            output.extend_from_slice(&rest[..start]);
            rest = &rest[start..];
            match parse_sgr(rest) {
                Sgr::Complete(len) => rest = &rest[len..],
                Sgr::Incomplete => {
                    self.pending = rest.to_vec();
                    rest = &[];
                }
                Sgr::Other => {
                    output.push(ESC);
                    rest = &rest[1..];
                }
            }
        }
        output.extend_from_slice(rest);

        self.inner.write_all(&output)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Drop for ColorStripWriter<W> {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            let _ = self.inner.write_all(&self.pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence},
    };

    use super::{ColorStripWriter, MAX_SGR_LEN};

    const DEFAULT_CASES: u32 = 96;
    const EXTENDED_CASES: u32 = 512;

    fn proptest_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    fn strip_with_mode(chunks: &[&[u8]], strip: bool) -> Vec<u8> {
        let mut output = Vec::new();
        {
            let mut writer = ColorStripWriter::new(&mut output, strip);
            for chunk in chunks {
                writer.write_all(chunk).unwrap();
            }
            writer.flush().unwrap();
        }
        output
    }

    fn strip_chunks(chunks: &[&[u8]]) -> Vec<u8> {
        strip_with_mode(chunks, true)
    }

    fn partition_bytes<'a>(input: &'a [u8], cut_points: &[usize]) -> Vec<&'a [u8]> {
        if input.is_empty() {
            return vec![&[]];
        }
        let mut offsets: Vec<usize> = cut_points.iter().map(|&p| p % (input.len() + 1)).collect();
        offsets.sort_unstable();
        let mut chunks = Vec::with_capacity(offsets.len() + 1);
        let mut start = 0;
        for end in offsets {
            chunks.push(&input[start..end]);
            start = end;
        }
        chunks.push(&input[start..]);
        chunks
    }

    #[derive(Debug, Clone)]
    struct Token {
        raw: Vec<u8>,
        expected: Vec<u8>,
        valid_utf8: bool,
    }

    fn plain_utf8_token() -> impl Strategy<Value = Token> {
        const ASCII_ALPHABET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 _:=.,/-";
        let ascii_chunk = prop::collection::vec(prop::sample::select(ASCII_ALPHABET), 0..=16)
            .prop_map(|bytes| String::from_utf8(bytes).unwrap());
        prop_oneof![
            Just("hello".to_owned()),
            Just("color=red ".to_owned()),
            Just("café".to_owned()),
            Just("日本語テスト".to_owned()),
            Just("привет".to_owned()),
            Just("🚀🔥".to_owned()),
            Just("e\u{0301}".to_owned()),
            Just("│─┌┐".to_owned()),
            Just("50%\r100%\n".to_owned()),
            Just("line1\r\nline2\n".to_owned()),
            ascii_chunk,
        ]
        .prop_map(|s| {
            let bytes = s.into_bytes();
            Token {
                raw: bytes.clone(),
                expected: bytes,
                valid_utf8: true,
            }
        })
    }

    fn plain_raw_bytes_token() -> impl Strategy<Value = Token> {
        prop::collection::vec(any::<u8>().prop_filter("non-ESC", |&b| b != 0x1b), 1..=8).prop_map(
            |bytes| {
                let valid_utf8 = std::str::from_utf8(&bytes).is_ok();
                Token {
                    raw: bytes.clone(),
                    expected: bytes,
                    valid_utf8,
                }
            },
        )
    }

    fn sgr_param_byte() -> impl Strategy<Value = u8> {
        prop_oneof![
            6 => b'0'..=b'9',
            2 => Just(b';'),
            2 => Just(b':'),
        ]
    }

    fn valid_sgr_token() -> impl Strategy<Value = Token> {
        // `ESC` at 0, `[` at 1, up to `MAX_SGR_LEN - 2` param bytes (indices
        // 2..MAX_SGR_LEN), then `m`.
        prop_oneof![
            Just(b"\x1b[m".to_vec()),
            Just(b"\x1b[0m".to_vec()),
            Just(b"\x1b[31m".to_vec()),
            Just(b"\x1b[39m".to_vec()),
            Just(b"\x1b[1;38;2;1;2;3m".to_vec()),
            Just(b"\x1b[38:2::255:0:0m".to_vec()),
            prop::collection::vec(sgr_param_byte(), 0..=(MAX_SGR_LEN - 2)).prop_map(|params| {
                let mut raw = Vec::with_capacity(params.len() + 3);
                raw.extend_from_slice(b"\x1b[");
                raw.extend_from_slice(&params);
                raw.push(b'm');
                raw
            }),
        ]
        .prop_map(|raw| Token {
            raw,
            expected: Vec::new(),
            valid_utf8: true,
        })
    }

    fn overlong_sgr_token() -> impl Strategy<Value = Token> {
        prop::collection::vec(sgr_param_byte(), (MAX_SGR_LEN - 1)..=(MAX_SGR_LEN + 6)).prop_map(
            |params| {
                let mut raw = Vec::with_capacity(params.len() + 3);
                raw.extend_from_slice(b"\x1b[");
                raw.extend_from_slice(&params);
                raw.push(b'm');
                Token {
                    expected: raw.clone(),
                    raw,
                    valid_utf8: true,
                }
            },
        )
    }

    fn non_sgr_escape_token() -> impl Strategy<Value = Token> {
        prop_oneof![
            Just((b"\x1b[1A".as_slice(), b"\x1b[1A".as_slice())),
            Just((b"\x1b[2K".as_slice(), b"\x1b[2K".as_slice())),
            Just((b"\x1b[?25l".as_slice(), b"\x1b[?25l".as_slice())),
            Just((
                b"\x1b]0;title\x07".as_slice(),
                b"\x1b]0;title\x07".as_slice()
            )),
            Just((
                b"\x1b]8;;https://turbo.build\x1b\\".as_slice(),
                b"\x1b]8;;https://turbo.build\x1b\\".as_slice(),
            )),
            Just((b"\x1b(B".as_slice(), b"\x1b(B".as_slice())),
            Just((b"\x1bM".as_slice(), b"\x1bM".as_slice())),
            Just((b"\x1b\x1b[31m".as_slice(), b"\x1b".as_slice())),
            Just((b"\x1b[31\x1b[32m".as_slice(), b"\x1b[31".as_slice())),
        ]
        .prop_map(|(raw, expected)| Token {
            raw: raw.to_vec(),
            expected: expected.to_vec(),
            valid_utf8: true,
        })
    }

    fn trailing_incomplete_token() -> impl Strategy<Value = Option<Token>> {
        prop_oneof![
            Just(None),
            Just(Some(b"\x1b".as_slice())),
            Just(Some(b"\x1b[".as_slice())),
            Just(Some(b"\x1b[3".as_slice())),
            Just(Some(b"\x1b[38;2;1".as_slice())),
        ]
        .prop_map(|opt| {
            opt.map(|bytes| Token {
                raw: bytes.to_vec(),
                expected: bytes.to_vec(),
                valid_utf8: true,
            })
        })
    }

    fn token_stream_strategy() -> impl Strategy<Value = (Vec<Token>, Option<Token>, Vec<usize>)> {
        let token = prop_oneof![
            4 => plain_utf8_token(),
            1 => plain_raw_bytes_token(),
            4 => valid_sgr_token(),
            1 => overlong_sgr_token(),
            3 => non_sgr_escape_token(),
        ];
        (
            prop::collection::vec(token, 0..16),
            trailing_incomplete_token(),
            prop::collection::vec(0usize..512, 0..24),
        )
    }

    fn raw_escape_heavy_bytes() -> impl Strategy<Value = (Vec<u8>, Vec<usize>)> {
        let piece = prop_oneof![
            3 => Just(b"\x1b".to_vec()),
            2 => Just(b"[".to_vec()),
            2 => Just(b"m".to_vec()),
            2 => Just(b"31".to_vec()),
            1 => Just(b";".to_vec()),
            1 => Just(b":".to_vec()),
            2 => Just("🚀".as_bytes().to_vec()),
            2 => Just("日本語".as_bytes().to_vec()),
            1 => prop::collection::vec(any::<u8>(), 1..=4),
        ];
        (
            prop::collection::vec(piece, 0..24).prop_map(|parts| parts.concat()),
            prop::collection::vec(0usize..512, 0..24),
        )
    }

    fn assert_token_stream_case(tokens: &[Token], trailing: Option<&Token>, cut_points: &[usize]) {
        let mut raw = Vec::new();
        let mut expected = Vec::new();
        let mut all_valid_utf8 = true;
        for token in tokens.iter().chain(trailing) {
            raw.extend_from_slice(&token.raw);
            expected.extend_from_slice(&token.expected);
            all_valid_utf8 &= token.valid_utf8;
        }

        let whole_stripped = strip_chunks(&[&raw]);
        assert_eq!(whole_stripped, expected, "whole write matches oracle");
        if all_valid_utf8 {
            assert!(
                std::str::from_utf8(&whole_stripped).is_ok(),
                "stripping valid UTF-8 preserves UTF-8 validity"
            );
        }

        let chunks = partition_bytes(&raw, cut_points);
        assert_eq!(
            strip_chunks(&chunks),
            expected,
            "arbitrary chunking matches whole write and oracle"
        );

        let single_bytes: Vec<&[u8]> = raw.chunks(1).collect();
        assert_eq!(
            strip_chunks(&single_bytes),
            expected,
            "1-byte chunking matches whole write and oracle"
        );

        assert_eq!(
            strip_with_mode(&[&raw], false),
            raw,
            "disabled mode whole write passes bytes through unchanged"
        );
        assert_eq!(
            strip_with_mode(&chunks, false),
            raw,
            "disabled mode chunked write passes bytes through unchanged"
        );
    }

    fn assert_arbitrary_bytes_chunking_case(input: &[u8], cut_points: &[usize]) {
        let chunks = partition_bytes(input, cut_points);
        let single_bytes: Vec<&[u8]> = input.chunks(1).collect();

        let whole_stripped = strip_chunks(&[input]);
        assert_eq!(
            strip_chunks(&chunks),
            whole_stripped,
            "chunked strip matches whole write"
        );
        assert_eq!(
            strip_chunks(&single_bytes),
            whole_stripped,
            "1-byte strip matches whole write"
        );

        assert_eq!(strip_with_mode(&[input], false), input);
        assert_eq!(strip_with_mode(&chunks, false), input);
    }

    #[test]
    fn proptest_token_stream_matches_oracle_across_chunkings() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |((tokens, trailing, cut_points) in token_stream_strategy())| {
                assert_token_stream_case(&tokens, trailing.as_ref(), &cut_points);
            }
        );
    }

    #[test]
    fn proptest_arbitrary_bytes_chunking_equivalence() {
        proptest!(
            proptest_config(DEFAULT_CASES),
            |((input, cut_points) in raw_escape_heavy_bytes())| {
                assert_arbitrary_bytes_chunking_case(&input, &cut_points);
            }
        );
    }

    #[test]
    #[ignore = "extended proptest exploration for ColorStripWriter"]
    fn extended_color_strip_writer_exploration() {
        proptest!(
            proptest_config(EXTENDED_CASES),
            |((tokens, trailing, cut_points) in token_stream_strategy())| {
                assert_token_stream_case(&tokens, trailing.as_ref(), &cut_points);
            }
        );
        proptest!(
            proptest_config(EXTENDED_CASES),
            |((input, cut_points) in raw_escape_heavy_bytes())| {
                assert_arbitrary_bytes_chunking_case(&input, &cut_points);
            }
        );
    }

    #[test]
    fn sgr_length_boundary_split_escapes_and_drop_flush() {
        let max_params = "1".repeat(MAX_SGR_LEN - 2);
        let at_limit = format!("a\x1b[{max_params}mb");
        assert_eq!(strip_chunks(&[at_limit.as_bytes()]), b"ab");

        let over_params = "1".repeat(MAX_SGR_LEN - 1);
        let over_limit = format!("a\x1b[{over_params}mb");
        assert_eq!(
            strip_chunks(&[over_limit.as_bytes()]),
            over_limit.as_bytes(),
            "sequence exceeding MAX_SGR_LEN is preserved unchanged"
        );

        let cases: &[(&[u8], &[u8])] = &[
            (
                "日本語\x1b[31m🚀\x1b[39mcafé\x1b[38:2::255:0:0m!\x1b[m".as_bytes(),
                "日本語🚀café!".as_bytes(),
            ),
            (
                b"50%\x1b[1A\x1b[2K\x1b[?25l\x1b]0;title\x07\x1b(B100%",
                b"50%\x1b[1A\x1b[2K\x1b[?25l\x1b]0;title\x07\x1b(B100%",
            ),
            (b"\x1b\x1b[31mred\x1b[0m", b"\x1bred"),
            (b"\x1b[31\x1b[32mhi\x1b[0m", b"\x1b[31hi"),
            (b"done\x1b", b"done\x1b"),
            (b"done\x1b[", b"done\x1b["),
            (b"done\x1b[3", b"done\x1b[3"),
        ];

        for &(input, expected) in cases {
            for split in 0..=input.len() {
                let (head, tail) = input.split_at(split);
                assert_eq!(
                    strip_chunks(&[head, tail]),
                    expected,
                    "input={input:?} split at {split}"
                );
            }
        }
    }

    struct FailingWriter(io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(self.0))
        }
    }

    #[test]
    fn propagates_inner_writer_and_flush_errors() {
        for strip in [false, true] {
            let mut writer = ColorStripWriter::new(FailingWriter(io::ErrorKind::BrokenPipe), strip);
            assert_eq!(
                writer
                    .write_all(b"hello\x1b[31m!\x1b[0m")
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::BrokenPipe,
                "write error propagates when strip={strip}"
            );
            assert_eq!(
                writer.flush().unwrap_err().kind(),
                io::ErrorKind::BrokenPipe,
                "flush error propagates when strip={strip}"
            );
        }
    }
}
