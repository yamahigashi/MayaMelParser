use encoding_rs::{Encoding, GBK, SHIFT_JIS};
use std::borrow::Cow;
use std::str::Utf8Error;
use std::sync::{Arc, OnceLock};

use mel_syntax::{SourceMapEdit, TextRange, range_end, range_start, text_range};

use crate::{DecodeDiagnostic, SourceEncoding};

pub(crate) struct DecodedSource<'a> {
    pub(crate) encoding: SourceEncoding,
    pub(crate) text: Cow<'a, str>,
    pub(crate) offset_map: OffsetMap,
    pub(crate) diagnostics: Vec<DecodeDiagnostic>,
}

pub(crate) struct DecodedOwnedSource {
    pub(crate) encoding: SourceEncoding,
    pub(crate) text: String,
    pub(crate) offset_map: OffsetMap,
    pub(crate) diagnostics: Vec<DecodeDiagnostic>,
}

#[derive(Debug, Clone)]
struct EditRun {
    source_start: usize,
    display_start: usize,
    source_width: usize,
    display_width: usize,
    count: usize,
}

impl EditRun {
    fn source_offset(&self, display: usize) -> u32 {
        let distance = display - self.display_start;
        let run_len = self.count * self.display_width;
        let source = if distance >= run_len {
            self.source_start + self.count * self.source_width + (distance - run_len)
        } else {
            self.source_start + distance.div_ceil(self.display_width) * self.source_width
        };
        source as u32
    }

    fn edit(&self, index: usize) -> SourceMapEdit {
        let source = self.source_start + index * self.source_width;
        let display = self.display_start + index * self.display_width;
        SourceMapEdit::new(
            source as u32,
            (source + self.source_width) as u32,
            display as u32,
            (display + self.display_width) as u32,
        )
    }
}

#[derive(Debug, Clone)]
enum OffsetMapKind {
    Identity {
        len: usize,
    },
    Sparse {
        source_len: usize,
        display_len: usize,
        edits: Arc<[SourceMapEdit]>,
        index: Option<RunIndex>,
    },
}

#[derive(Debug, Clone)]
struct RunIndex {
    runs: Vec<EditRun>,
    blocks: Vec<usize>,
}

impl RunIndex {
    fn new(runs: Vec<EditRun>) -> Self {
        let mut blocks = Vec::new();
        for (index, run) in runs.iter().enumerate() {
            let block = run.display_start / DISPLAY_BLOCK;
            if blocks.len() <= block {
                blocks.resize(block + 1, index);
            }
        }
        Self { runs, blocks }
    }

    fn source_offset(&self, display: usize) -> u32 {
        let block = display / DISPLAY_BLOCK;
        let start = self
            .blocks
            .get(block)
            .copied()
            .unwrap_or(self.runs.len())
            .saturating_sub(1);
        let end = self
            .blocks
            .get(block + 1)
            .copied()
            .unwrap_or(self.runs.len());
        let runs = &self.runs[start..end];
        let count = runs.partition_point(|run| run.display_start <= display);
        runs[..count]
            .last()
            .map_or(display as u32, |run| run.source_offset(display))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OffsetMap {
    kind: OffsetMapKind,
}

impl OffsetMap {
    fn identity(len: usize) -> Self {
        Self {
            kind: OffsetMapKind::Identity { len },
        }
    }

    fn map_offset(&self, offset: u32) -> u32 {
        match &self.kind {
            OffsetMapKind::Identity { len } => {
                u32::try_from(usize::try_from(offset).unwrap_or(*len).min(*len)).unwrap_or(u32::MAX)
            }
            OffsetMapKind::Sparse {
                source_len,
                display_len,
                edits,
                index,
            } => match index {
                Some(index) => index.source_offset((offset as usize).min(*display_len)),
                None => sparse_display_to_source(*source_len, *display_len, edits, offset as usize),
            },
        }
    }

    pub(crate) fn map_range(&self, range: TextRange) -> TextRange {
        text_range(
            self.map_offset(range_start(range)),
            self.map_offset(range_end(range)),
        )
    }

    pub(crate) fn source_map(&self) -> mel_syntax::SourceMap {
        match &self.kind {
            OffsetMapKind::Identity { len } => mel_syntax::SourceMap::identity(*len),
            OffsetMapKind::Sparse {
                source_len,
                display_len,
                edits,
                ..
            } => mel_syntax::SourceMap::from_sparse_edits(
                *source_len,
                *display_len,
                Arc::clone(edits),
            ),
        }
    }
}

pub(crate) fn decode_source_auto(input: &[u8]) -> DecodedSource<'_> {
    match std::str::from_utf8(input) {
        Ok(text) => DecodedSource {
            encoding: SourceEncoding::Utf8,
            text: Cow::Borrowed(text),
            offset_map: OffsetMap::identity(text.len()),
            diagnostics: Vec::new(),
        },
        Err(error) => decode_source_auto_with_error(input, error),
    }
}

pub(crate) fn decode_owned_bytes_auto(input: Vec<u8>) -> DecodedOwnedSource {
    match String::from_utf8(input) {
        Ok(text) => {
            let len = text.len();
            DecodedOwnedSource {
                encoding: SourceEncoding::Utf8,
                text,
                offset_map: OffsetMap::identity(len),
                diagnostics: Vec::new(),
            }
        }
        Err(error) => decode_source_auto(error.as_bytes()).into_owned(),
    }
}

fn decode_source_auto_with_error(input: &[u8], utf8_error: Utf8Error) -> DecodedSource<'_> {
    let sample = decode_auto_sample(input, utf8_error.valid_up_to());
    let utf8_lossy_rank = decode_utf8_lossy_sample_rank(sample);
    let cp932_rank = decode_non_utf8_sample_rank(sample, SourceEncoding::Cp932);
    let gbk_rank = decode_non_utf8_sample_rank(sample, SourceEncoding::Gbk);
    let (best_encoding, best_non_utf8_rank) = if cp932_rank <= gbk_rank {
        (SourceEncoding::Cp932, cp932_rank)
    } else {
        (SourceEncoding::Gbk, gbk_rank)
    };

    if best_non_utf8_rank.0 == 0 && best_non_utf8_rank.1 < utf8_lossy_rank.1 {
        let decoded = decode_source_with_encoding(input, best_encoding);
        if decoded.diagnostics.is_empty() {
            return decoded;
        }
    }

    decode_lossy_utf8_with_error(input, utf8_error.valid_up_to() as u32, utf8_error)
}

pub(crate) fn decode_source_with_encoding(
    input: &[u8],
    encoding: SourceEncoding,
) -> DecodedSource<'_> {
    if matches!(encoding, SourceEncoding::Utf8) {
        return match std::str::from_utf8(input) {
            Ok(text) => DecodedSource {
                encoding,
                text: Cow::Borrowed(text),
                offset_map: OffsetMap::identity(text.len()),
                diagnostics: Vec::new(),
            },
            Err(error) => decode_lossy_utf8_with_error(input, error.valid_up_to() as u32, error),
        };
    }

    if Encoding::ascii_valid_up_to(input) == input.len() {
        let text = std::str::from_utf8(input).unwrap_or_default();
        return DecodedSource {
            encoding,
            text: Cow::Borrowed(text),
            offset_map: OffsetMap::identity(text.len()),
            diagnostics: Vec::new(),
        };
    }

    let (text, offset_map, had_errors) = decode_characters(input, encoding);
    let diagnostics = if had_errors {
        vec![DecodeDiagnostic {
            message: format!(
                "source is not valid {}; decoded with replacement",
                encoding.label()
            )
            .into(),
            range: text_range(0, input.len() as u32),
        }]
    } else {
        Vec::new()
    };

    DecodedSource {
        encoding,
        text: Cow::Owned(text),
        offset_map,
        diagnostics,
    }
}

pub(crate) fn decode_owned_bytes_with_encoding(
    input: Vec<u8>,
    encoding: SourceEncoding,
) -> DecodedOwnedSource {
    if matches!(encoding, SourceEncoding::Utf8) {
        return match String::from_utf8(input) {
            Ok(text) => {
                let len = text.len();
                DecodedOwnedSource {
                    encoding,
                    text,
                    offset_map: OffsetMap::identity(len),
                    diagnostics: Vec::new(),
                }
            }
            Err(error) => {
                decode_source_with_encoding(error.as_bytes(), SourceEncoding::Utf8).into_owned()
            }
        };
    }

    if Encoding::ascii_valid_up_to(&input) == input.len() {
        let text = String::from_utf8(input).unwrap_or_default();
        let len = text.len();
        return DecodedOwnedSource {
            encoding,
            text,
            offset_map: OffsetMap::identity(len),
            diagnostics: Vec::new(),
        };
    }

    decode_source_with_encoding(&input, encoding).into_owned()
}

impl DecodedSource<'_> {
    fn into_owned(self) -> DecodedOwnedSource {
        DecodedOwnedSource {
            encoding: self.encoding,
            text: self.text.into_owned(),
            offset_map: self.offset_map,
            diagnostics: self.diagnostics,
        }
    }
}

fn sparse_display_to_source(
    source_len: usize,
    display_len: usize,
    edits: &[SourceMapEdit],
    offset: usize,
) -> u32 {
    let clamped = offset.min(display_len) as u32;
    let Some(index) = edits
        .partition_point(|edit| edit.display_start() <= clamped)
        .checked_sub(1)
    else {
        return clamped;
    };
    let edit = edits[index];
    if clamped == edit.display_start() {
        return edit.source_start();
    }
    if clamped <= edit.display_end() {
        return edit.source_end();
    }
    let mapped = (clamped as i64 - (edit.display_end() as i64 - edit.source_end() as i64))
        .clamp(0, source_len as i64);
    mapped as u32
}

fn decode_auto_sample(input: &[u8], valid_up_to: usize) -> &[u8] {
    const SAMPLE_PREFIX_CONTEXT: usize = 256;
    const SAMPLE_MAX_BYTES: usize = 64 * 1024;

    let start = valid_up_to.saturating_sub(SAMPLE_PREFIX_CONTEXT);
    let end = input.len().min(start.saturating_add(SAMPLE_MAX_BYTES));
    &input[start..end]
}

fn decode_utf8_lossy_sample_rank(sample: &[u8]) -> (u8, usize, u8) {
    let text = String::from_utf8_lossy(sample);
    (
        1,
        suspicious_text_score(text.as_ref()),
        decode_encoding_bias(SourceEncoding::Utf8),
    )
}

fn decode_non_utf8_sample_rank(sample: &[u8], encoding: SourceEncoding) -> (u8, usize, u8) {
    let decoded = decode_source_with_encoding(sample, encoding);
    (
        u8::from(!decoded.diagnostics.is_empty()),
        suspicious_text_score(&decoded.text),
        decode_encoding_bias(encoding),
    )
}

fn decode_encoding_bias(encoding: SourceEncoding) -> u8 {
    match encoding {
        SourceEncoding::Cp932 => 0,
        SourceEncoding::Gbk => 1,
        SourceEncoding::Utf8 => 2,
        SourceEncoding::Cp949 => 3,
        SourceEncoding::Cp950 => 4,
        SourceEncoding::Windows1252 => 5,
    }
}

fn suspicious_text_score(text: &str) -> usize {
    text.chars().map(suspicious_char_weight).sum()
}

fn suspicious_char_weight(ch: char) -> usize {
    match ch {
        '\u{FFFD}' => 1,
        '\u{0080}'..='\u{009F}' => 1,
        '\u{E000}'..='\u{F8FF}' => 1,
        '\u{FF61}'..='\u{FF9F}' => 1,
        _ => 0,
    }
}

fn decode_lossy_utf8_with_error(
    input: &[u8],
    start: u32,
    error: std::str::Utf8Error,
) -> DecodedSource<'_> {
    let end = error
        .error_len()
        .map_or(input.len() as u32, |len| start + len as u32);
    let (text, offset_map, _) = decode_characters(input, SourceEncoding::Utf8);

    DecodedSource {
        encoding: SourceEncoding::Utf8,
        offset_map,
        text: Cow::Owned(text),
        diagnostics: vec![DecodeDiagnostic {
            message: "source is not valid UTF-8; decoded lossily".into(),
            range: text_range(start, end),
        }],
    }
}

const DISPLAY_BLOCK: usize = 256;

fn decode_characters(input: &[u8], encoding: SourceEncoding) -> (String, OffsetMap, bool) {
    let mut text = String::with_capacity(input.len());
    let mut runs: Vec<EditRun> = Vec::new();
    let mut edit_count = 0;
    let table = legacy_table(encoding);
    let mut offset = 0;
    let mut had_errors = false;
    while offset < input.len() {
        let bytes = &input[offset..];
        if bytes[0].is_ascii() {
            let ascii = Encoding::ascii_valid_up_to(bytes);
            text.push_str(std::str::from_utf8(&bytes[..ascii]).expect("ASCII run"));
            offset += ascii;
            continue;
        }
        let width = character_width(bytes, encoding);
        let start = text.len();
        let ch = lookup_character(&bytes[..width], table).unwrap_or_else(|| {
            had_errors = true;
            match encoding {
                SourceEncoding::Utf8 => char::REPLACEMENT_CHARACTER,
                SourceEncoding::Cp932 if width == 2 => '・',
                _ => '?',
            }
        });
        text.push(ch);
        if width != ch.len_utf8() || (encoding == SourceEncoding::Utf8 && width > 1) {
            let display_width = ch.len_utf8();
            if let Some(run) = runs.last_mut().filter(|run| {
                run.source_width == width
                    && run.display_width == display_width
                    && run.source_start + run.count * width == offset
            }) {
                run.count += 1;
            } else {
                runs.push(EditRun {
                    source_start: offset,
                    display_start: start,
                    source_width: width,
                    display_width,
                    count: 1,
                });
            }
            edit_count += 1;
        }
        offset += width;
    }
    let map = if runs.is_empty() {
        OffsetMap::identity(input.len())
    } else {
        let mut run_index = 0;
        let mut within_run = 0;
        let edits = (0..edit_count)
            .map(|_| {
                let run = &runs[run_index];
                let edit = run.edit(within_run);
                within_run += 1;
                if within_run == run.count {
                    run_index += 1;
                    within_run = 0;
                }
                edit
            })
            .collect();
        OffsetMap {
            kind: OffsetMapKind::Sparse {
                source_len: input.len(),
                display_len: text.len(),
                edits,
                index: (input.len().max(text.len()) <= u32::MAX as usize
                    && text.len() / DISPLAY_BLOCK <= edit_count
                    && runs.len() <= edit_count / 4)
                    .then(|| RunIndex::new(runs)),
            },
        }
    };
    (text, map, had_errors)
}

pub(super) fn character_width(bytes: &[u8], encoding: SourceEncoding) -> usize {
    let first = bytes[0];
    let lead = match encoding {
        SourceEncoding::Utf8 => {
            let width = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return 1,
            };
            let prefix = &bytes[..width.min(bytes.len())];
            return match std::str::from_utf8(prefix) {
                Ok(_) => width,
                Err(error) => error.error_len().unwrap_or(prefix.len()),
            };
        }
        SourceEncoding::Cp932 => matches!(first, 0x81..=0x9f | 0xe0..=0xfc),
        SourceEncoding::Gbk | SourceEncoding::Cp949 | SourceEncoding::Cp950 => {
            (0x81..=0xfe).contains(&first)
        }
        SourceEncoding::Windows1252 => false,
    };
    if lead && bytes.get(1).is_some_and(|&b| b != 10) {
        2
    } else {
        1
    }
}

#[cfg(test)]
pub(super) fn decode_character(bytes: &[u8], encoding: SourceEncoding) -> Option<char> {
    lookup_character(bytes, legacy_table(encoding))
}

fn legacy_table(encoding: SourceEncoding) -> Option<&'static [Option<char>]> {
    type Table = OnceLock<Box<[Option<char>]>>;
    static CP932: Table = OnceLock::new();
    static GBK_TABLE: Table = OnceLock::new();
    static CP949: Table = OnceLock::new();
    static CP950: Table = OnceLock::new();
    static WINDOWS1252: Table = OnceLock::new();

    let table = match encoding {
        SourceEncoding::Cp932 => &CP932,
        SourceEncoding::Gbk => &GBK_TABLE,
        SourceEncoding::Cp949 => &CP949,
        SourceEncoding::Cp950 => &CP950,
        SourceEncoding::Windows1252 => &WINDOWS1252,
        SourceEncoding::Utf8 => return None,
    }
    .get_or_init(|| {
        let singles = (0x80..=0xff).map(|byte| decode_legacy_character(&[byte], encoding));
        let pairs =
            (0x8000u16..=0xffff).map(|pair| decode_legacy_character(&pair.to_be_bytes(), encoding));
        singles.chain(pairs).collect()
    });
    Some(table)
}

fn lookup_character(bytes: &[u8], table: Option<&[Option<char>]>) -> Option<char> {
    let Some(table) = table else {
        return std::str::from_utf8(bytes).ok()?.chars().next();
    };
    let index = match *bytes {
        [byte] => usize::from(byte - 0x80),
        [lead, trail] => 128 + usize::from(u16::from_be_bytes([lead, trail]) - 0x8000),
        _ => unreachable!(),
    };
    table[index]
}

fn decode_legacy_character(bytes: &[u8], encoding: SourceEncoding) -> Option<char> {
    if bytes == [0x80] && matches!(encoding, SourceEncoding::Cp949 | SourceEncoding::Cp950) {
        return Some(char::from(0x80));
    }
    if let [lead, trail] = *bytes {
        let pair = u16::from_be_bytes([lead, trail]);
        if let Some(mapped) = super::windows_mapping::override_mapping(encoding, pair) {
            return mapped;
        }
    }
    let mut decoder = encoding_rs_encoding(encoding).new_decoder_without_bom_handling();
    let mut output = [0; 8];
    let (result, _, written) = decoder.decode_to_utf8_without_replacement(bytes, &mut output, true);
    if result != encoding_rs::DecoderResult::InputEmpty {
        return None;
    }
    let mut chars = std::str::from_utf8(&output[..written]).ok()?.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}

impl SourceEncoding {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Cp932 => "cp932",
            Self::Gbk => "gbk",
            Self::Cp949 => "cp949",
            Self::Cp950 => "cp950",
            Self::Windows1252 => "windows-1252",
        }
    }
}

fn encoding_rs_encoding(encoding: SourceEncoding) -> &'static Encoding {
    match encoding {
        SourceEncoding::Utf8 => encoding_rs::UTF_8,
        SourceEncoding::Cp932 => SHIFT_JIS,
        SourceEncoding::Gbk => GBK,
        SourceEncoding::Cp949 => encoding_rs::EUC_KR,
        SourceEncoding::Cp950 => encoding_rs::BIG5,
        SourceEncoding::Windows1252 => encoding_rs::WINDOWS_1252,
    }
}

#[cfg(test)]
mod index_equivalence {
    use super::*;

    const ASCII: &[u8] = b"x";
    const HALF_WIDTH_KANA: &[u8] = &[0xb1];
    const KANJI: &[u8] = &[0x93, 0xfa];

    fn check(groups: &[(&[u8], usize)], indexed: bool) {
        let mut input = Vec::new();
        let mut expected = Vec::new();
        let mut display_len = 0;
        for &(bytes, count) in groups {
            let width = if bytes == ASCII { 1 } else { 3 };
            for _ in 0..count {
                let source_start = input.len();
                input.extend_from_slice(bytes);
                if width != bytes.len() {
                    expected.push(SourceMapEdit::new(
                        source_start as u32,
                        input.len() as u32,
                        display_len as u32,
                        (display_len + width) as u32,
                    ));
                }
                display_len += width;
            }
        }

        let (text, map, had_errors) = decode_characters(&input, SourceEncoding::Cp932);
        assert!(!had_errors);
        assert_eq!(text.len(), display_len);
        let OffsetMapKind::Sparse { edits, index, .. } = &map.kind else {
            panic!("expected sparse edits");
        };
        assert_eq!(index.is_some(), indexed);
        assert_eq!(edits.as_ref(), expected.as_slice());
        for offset in 0..=display_len + 2 {
            assert_eq!(
                map.map_offset(offset as u32),
                sparse_display_to_source(input.len(), display_len, &expected, offset),
                "display offset {offset}, indexed {indexed}"
            );
        }
    }

    #[test]
    fn run_index_matches_sparse_lookup_across_blocks() {
        for prefix in [DISPLAY_BLOCK - 1, DISPLAY_BLOCK, DISPLAY_BLOCK + 1] {
            check(
                &[
                    (ASCII, prefix),
                    (KANJI, 300),
                    (ASCII, 600),
                    (HALF_WIDTH_KANA, 300),
                ],
                true,
            );
        }
        check(&[(ASCII, DISPLAY_BLOCK * 8), (KANJI, 4)], false);
        check(&[(KANJI, 2), (HALF_WIDTH_KANA, 2)], false);
    }

    #[test]
    fn run_index_matches_sparse_lookup_for_generated_streams() {
        let mut state = 20261205u32;
        let mut next = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            state >> 16
        };
        for _ in 0..96 {
            let mut groups = vec![(KANJI, 8)];
            for _ in 0..24 {
                let bytes = [ASCII, HALF_WIDTH_KANA, KANJI][next() as usize % 3];
                groups.push((bytes, 4 + next() as usize % 24));
            }
            check(&groups, true);
        }
    }
}
