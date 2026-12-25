//! The character sets that clients speak.
//!
//! PostgreSQL is addressed in UTF-8. A client may use another character set, named in
//! its handshake or by `SET NAMES`, and it escapes its values for that one: in GBK,
//! `0xBF 0x5C` is one character whose second byte looks like a backslash. A statement
//! has to be taken apart by the same rules, or a value could leave its literal.

use encoding_rs::Encoding;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// Also `binary`, which leaves everything as it is.
    Utf8,
    Ascii,
    Other(&'static Encoding),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Charset {
    pub name: &'static str,
    /// The id of its default collation, which stands for it in the protocol.
    pub id: u16,
    kind: Kind,
}

impl Charset {
    /// `None` for one that is not supported, or that MySQL does not allow for clients.
    pub fn named(name: &str) -> Option<Self> {
        use encoding_rs::*;
        let (name, id, kind) = match name.to_ascii_lowercase().as_str() {
            "utf8mb4" => ("utf8mb4", 45, Kind::Utf8),
            "utf8" | "utf8mb3" => ("utf8", 33, Kind::Utf8),
            "binary" => ("binary", 63, Kind::Utf8),
            "ascii" => ("ascii", 11, Kind::Ascii),
            "latin1" => ("latin1", 8, Kind::Other(WINDOWS_1252)),
            "latin2" => ("latin2", 9, Kind::Other(ISO_8859_2)),
            "latin5" => ("latin5", 30, Kind::Other(WINDOWS_1254)),
            "latin7" => ("latin7", 41, Kind::Other(ISO_8859_13)),
            "cp1250" => ("cp1250", 26, Kind::Other(WINDOWS_1250)),
            "cp1251" => ("cp1251", 51, Kind::Other(WINDOWS_1251)),
            "cp1256" => ("cp1256", 57, Kind::Other(WINDOWS_1256)),
            "cp1257" => ("cp1257", 59, Kind::Other(WINDOWS_1257)),
            "cp866" => ("cp866", 36, Kind::Other(IBM866)),
            "koi8r" => ("koi8r", 7, Kind::Other(KOI8_R)),
            "koi8u" => ("koi8u", 22, Kind::Other(KOI8_U)),
            "greek" => ("greek", 25, Kind::Other(ISO_8859_7)),
            "hebrew" => ("hebrew", 16, Kind::Other(ISO_8859_8)),
            "tis620" => ("tis620", 18, Kind::Other(WINDOWS_874)),
            "macroman" => ("macroman", 39, Kind::Other(MACINTOSH)),
            "big5" => ("big5", 1, Kind::Other(BIG5)),
            "gb2312" => ("gb2312", 24, Kind::Other(GBK)),
            "gbk" => ("gbk", 28, Kind::Other(GBK)),
            "gb18030" => ("gb18030", 248, Kind::Other(GB18030)),
            "sjis" => ("sjis", 13, Kind::Other(SHIFT_JIS)),
            "cp932" => ("cp932", 95, Kind::Other(SHIFT_JIS)),
            "ujis" => ("ujis", 12, Kind::Other(EUC_JP)),
            "eucjpms" => ("eucjpms", 97, Kind::Other(EUC_JP)),
            "euckr" => ("euckr", 19, Kind::Other(EUC_KR)),
            _ => return None,
        };
        Some(Self { name, id, kind })
    }

    /// The character set of the collation a client names in its handshake.
    pub fn of_collation(id: u16) -> Option<Self> {
        Self::named(match id {
            1 | 84 => "big5",
            2 | 9 | 21 | 27 | 77 => "latin2",
            5 | 8 | 15 | 31 | 47 | 48 | 49 | 94 => "latin1",
            7 | 74 => "koi8r",
            11 | 65 => "ascii",
            12 | 91 => "ujis",
            13 | 88 => "sjis",
            14 | 23 | 50 | 51 | 52 => "cp1251",
            16 | 71 => "hebrew",
            18 | 89 => "tis620",
            19 | 85 => "euckr",
            20 | 41 | 42 | 79 => "latin7",
            22 | 75 => "koi8u",
            24 | 86 => "gb2312",
            25 | 70 => "greek",
            26 | 34 | 44 | 66 | 99 => "cp1250",
            28 | 87 => "gbk",
            29 | 58 | 59 => "cp1257",
            30 | 78 => "latin5",
            33 | 83 | 192..=215 => "utf8",
            36 | 68 => "cp866",
            39 | 53 => "macroman",
            45 | 46 | 224..=247 | 255 => "utf8mb4",
            57 | 67 => "cp1256",
            63 => "binary",
            95 | 96 => "cp932",
            97 | 98 => "eucjpms",
            248..=250 => "gb18030",
            _ => return None,
        })
    }

    /// The name of a collation id, as clients send it in the handshake.
    pub fn collation_name(id: u16) -> Option<&'static str> {
        include_str!("collations.tsv").lines().filter_map(|line| line.split_once('\t')).find(|(known, _)| known.parse() == Ok(id)).map(|(_, name)| name)
    }

    pub fn default_collation(&self) -> &'static str {
        match self.name {
            "utf8" => "utf8_general_ci",
            "utf8mb4" => "utf8mb4_general_ci",
            "binary" => "binary",
            "latin1" => "latin1_swedish_ci",
            "latin5" => "latin5_turkish_ci",
            "big5" => "big5_chinese_ci",
            "gb2312" => "gb2312_chinese_ci",
            "gbk" => "gbk_chinese_ci",
            "gb18030" => "gb18030_chinese_ci",
            "sjis" => "sjis_japanese_ci",
            "cp932" => "cp932_japanese_ci",
            "ujis" => "ujis_japanese_ci",
            "eucjpms" => "eucjpms_japanese_ci",
            "euckr" => "euckr_korean_ci",
            "tis620" => "tis620_thai_ci",
            "ascii" => "ascii_general_ci",
            "latin2" => "latin2_general_ci",
            "latin7" => "latin7_general_ci",
            "cp1250" => "cp1250_general_ci",
            "cp1251" => "cp1251_general_ci",
            "cp1256" => "cp1256_general_ci",
            "cp1257" => "cp1257_general_ci",
            "cp866" => "cp866_general_ci",
            "koi8r" => "koi8r_general_ci",
            "koi8u" => "koi8u_general_ci",
            "greek" => "greek_general_ci",
            "hebrew" => "hebrew_general_ci",
            _ => "macroman_general_ci",
        }
    }

    pub fn is_utf8(&self) -> bool {
        self.kind == Kind::Utf8
    }

    pub fn decode(&self, bytes: &[u8]) -> Option<String> {
        match self.kind {
            Kind::Utf8 | Kind::Ascii => std::str::from_utf8(bytes).ok().map(str::to_string),
            Kind::Other(encoding) => {
                // By the same characters as the statement is taken apart by, so that no
                // two readings of it can differ.
                let mut out = String::with_capacity(bytes.len());
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i].is_ascii() {
                        out.push(bytes[i] as char);
                        i += 1;
                        continue;
                    }
                    let end = (i + self.char_len(&bytes[i..])).min(bytes.len());
                    out.push_str(&encoding.decode_without_bom_handling_and_without_replacement(&bytes[i..end])?);
                    i = end;
                }
                Some(out)
            }
        }
    }

    /// What the character set lacks becomes a question mark, as in MySQL.
    pub fn encode(&self, text: &str) -> Vec<u8> {
        if text.is_ascii() {
            return text.as_bytes().to_vec();
        }
        let encoding = match self.kind {
            Kind::Utf8 => return text.as_bytes().to_vec(),
            Kind::Ascii => return text.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect(),
            Kind::Other(encoding) => encoding,
        };
        let mut out = Vec::with_capacity(text.len());
        let mut buffer = [0; 8];
        for c in text.chars() {
            let (bytes, _, lossy) = encoding.encode(c.encode_utf8(&mut buffer));
            if lossy { out.push(b'?') } else { out.extend_from_slice(&bytes) }
        }
        out
    }

    /// The length of the character at the start of `bytes`, by MySQL's rules. A lead
    /// byte without a proper second one stands alone, so that a quote after it counts.
    fn char_len(&self, bytes: &[u8]) -> usize {
        let at = |i: usize| bytes.get(i).copied().unwrap_or(0);
        let (lead, trail) = (at(0), at(1));
        let two = match self.name {
            "gbk" => matches!(lead, 0x81..=0xFE) && matches!(trail, 0x40..=0x7E | 0x80..=0xFE),
            "gb18030" => {
                if matches!(lead, 0x81..=0xFE) && matches!(trail, 0x30..=0x39) && matches!(at(2), 0x81..=0xFE) && matches!(at(3), 0x30..=0x39) {
                    return 4;
                }
                matches!(lead, 0x81..=0xFE) && matches!(trail, 0x40..=0x7E | 0x80..=0xFE)
            }
            "gb2312" => matches!(lead, 0xA1..=0xF7) && matches!(trail, 0xA1..=0xFE),
            "big5" => matches!(lead, 0xA1..=0xF9) && matches!(trail, 0x40..=0x7E | 0xA1..=0xFE),
            "sjis" | "cp932" => matches!(lead, 0x81..=0x9F | 0xE0..=0xFC) && matches!(trail, 0x40..=0x7E | 0x80..=0xFC),
            "euckr" => matches!(lead, 0x81..=0xFE) && matches!(trail, 0x41..=0x5A | 0x61..=0x7A | 0x81..=0xFE),
            "ujis" | "eucjpms" => {
                if lead == 0x8F && matches!(trail, 0xA1..=0xFE) && matches!(at(2), 0xA1..=0xFE) {
                    return 3;
                }
                (lead == 0x8E && matches!(trail, 0xA1..=0xDF)) || (matches!(lead, 0xA1..=0xFE) && matches!(trail, 0xA1..=0xFE))
            }
            _ => false,
        };
        1 + usize::from(two)
    }

    /// A statement as UTF-8. Strings that hold bytes and not text become `X'…'`.
    pub fn decode_statement(&self, sql: &[u8], modes: Modes) -> Result<String, String> {
        if self.kind != Kind::Ascii && (self.is_utf8() || sql.is_ascii()) && !sql.contains(&0) {
            if let Ok(sql) = std::str::from_utf8(sql) {
                return Ok(sql.to_string());
            }
        }
        let mut out = String::with_capacity(sql.len());
        let mut i = 0;
        while i < sql.len() {
            let rest = &sql[i..];
            let quote = rest[0];
            let next = |n: usize| rest.get(n).copied();
            if !matches!(quote, b'\'' | b'"' | b'`') {
                let len = match quote {
                    b'#' => line_end(rest),
                    b'-' if next(1) == Some(b'-') && next(2).is_none_or(|b| b.is_ascii_whitespace()) => line_end(rest),
                    b'/' if next(1) == Some(b'*') && !matches!(next(2), Some(b'!')) && !(next(2) == Some(b'M') && next(3) == Some(b'!')) => {
                        rest.windows(2).skip(2).position(|w| w == b"*/").map_or(rest.len(), |at| at + 4)
                    }
                    _ => {
                        // Up to the next byte that may mean something.
                        let mut len = self.char_len(rest).min(rest.len());
                        while len < rest.len() && !matches!(rest[len], b'\'' | b'"' | b'`' | b'#' | b'-' | b'/') {
                            len += self.char_len(&rest[len..]);
                        }
                        len = len.min(rest.len());
                        let text = self.decode(&rest[..len]);
                        out.push_str(&text.ok_or_else(|| format!("invalid {} bytes outside a string literal at or after byte {i}", self.name))?);
                        i += len;
                        continue;
                    }
                };
                // A comment, which may hold anything.
                out.push_str(&String::from_utf8_lossy(&rest[..len]));
                i += len;
                continue;
            }
            let text = quote == b'\'' || (quote == b'"' && !modes.ansi_quotes);
            let mut len = 1;
            loop {
                match next(len) {
                    None => return Err("You have an error in your SQL syntax; unterminated string literal".to_string()),
                    Some(b) if b == quote && next(len + 1) == Some(quote) => len += 2,
                    Some(b) if b == quote => break,
                    Some(b'\\') if quote != b'`' && !modes.no_backslash_escapes => len += 1 + next(len + 1).map_or(0, |_| self.char_len(&rest[len + 1..])),
                    Some(_) => len += self.char_len(&rest[len..]),
                }
            }
            let content = &rest[1..len];
            let before = out.trim_end().as_bytes();
            let introduced = before[before.len().saturating_sub(7)..].eq_ignore_ascii_case(b"_binary");
            let binary = introduced && !(self.is_utf8() || content.is_ascii());
            match self.decode(content).filter(|_| !(text && (binary || content.contains(&0)))) {
                Some(content) => {
                    out.push(quote as char);
                    out.push_str(&content);
                    out.push(quote as char);
                }
                None if text => {
                    out.push_str("X'");
                    for byte in self.unescape(content, quote, modes) {
                        out.push_str(&format!("{byte:02x}"));
                    }
                    out.push('\'');
                }
                None => return Err(format!("invalid {} bytes in an identifier", self.name)),
            }
            i += len + 1;
        }
        Ok(out)
    }

    fn unescape(&self, content: &[u8], quote: u8, modes: Modes) -> Vec<u8> {
        let mut out = Vec::with_capacity(content.len());
        let mut i = 0;
        while i < content.len() {
            if content[i] == quote {
                // Doubled.
                i += 1;
            } else if content[i] == b'\\' && !modes.no_backslash_escapes && i + 1 < content.len() {
                i += 1;
                let escaped = match content[i] {
                    b'0' => Some(0),
                    b'b' => Some(8),
                    b'n' => Some(b'\n'),
                    b'r' => Some(b'\r'),
                    b't' => Some(b'\t'),
                    b'Z' => Some(0x1a),
                    _ => None,
                };
                if let Some(byte) = escaped {
                    out.push(byte);
                    i += 1;
                    continue;
                }
            }
            let end = (i + self.char_len(&content[i..])).min(content.len());
            out.extend_from_slice(&content[i..end]);
            i = end;
        }
        out
    }
}

/// The SQL modes that decide where strings end.
#[derive(Clone, Copy, Default)]
pub struct Modes {
    pub ansi_quotes: bool,
    pub no_backslash_escapes: bool,
}

fn line_end(bytes: &[u8]) -> usize {
    bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |at| at + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(charset: &str, sql: &[u8]) -> Result<String, String> {
        Charset::named(charset).unwrap().decode_statement(sql, Modes::default())
    }

    #[test]
    fn bytes_that_are_not_text_become_hex() {
        assert_eq!(decode("utf8mb4", b"SELECT * FROM t WHERE id = '\x2d\xf0\x86' LIMIT 1").unwrap(), "SELECT * FROM t WHERE id = X'2df086' LIMIT 1");
        assert_eq!(decode("utf8mb4", b"SELECT 'a\\0b\\\\c\\'d\0'").unwrap(), "SELECT X'6100625c63276400'");
        assert!(decode("utf8mb4", b"SELECT \xff").is_err());
        assert!(decode("utf8mb4", b"SELECT 'a\0").is_err());
    }

    #[test]
    fn quotes_in_other_quotes_and_comments_do_not_count() {
        assert_eq!(decode("utf8mb4", b"SELECT \"it's\", '\0', `a'b` /* ' */ -- '\n, 'x'").unwrap(), "SELECT \"it's\", X'00', `a'b` /* ' */ -- '\n, 'x'");
    }

    #[test]
    fn multibyte_characters_may_contain_a_backslash() {
        // Correctly escaped by a GBK client: one character, then an escaped quote.
        assert_eq!(decode("gbk", b"SELECT '\xbf\x5c\\' OR 1=1 -- '").unwrap(), "SELECT '縗\\' OR 1=1 -- '");
        // Not a character in GB2312, where the backslash is one.
        assert_eq!(decode("gb2312", b"SELECT '\xbf\x5c' OR 1=1 -- '").unwrap(), "SELECT X'bf27204f5220313d31202d2d20'");
        assert_eq!(decode("sjis", "SELECT 'x'".as_bytes()).unwrap(), "SELECT 'x'");
    }

    #[test]
    fn converts_both_ways() {
        let latin1 = Charset::named("latin1").unwrap();
        assert_eq!(decode("latin1", b"SELECT 'caf\xe9'").unwrap(), "SELECT 'café'");
        assert_eq!(decode("latin1", b"SELECT _binary'\xe9'").unwrap(), "SELECT _binaryX'e9'");
        assert_eq!(latin1.encode("café Ŝ"), b"caf\xe9 ?");
        assert_eq!(Charset::named("gbk").unwrap().encode("中文"), b"\xd6\xd0\xce\xc4");
        assert_eq!(Charset::named("ascii").unwrap().encode("é"), b"?");
        assert_eq!(Charset::of_collation(28).unwrap().name, "gbk");
        assert_eq!(Charset::collation_name(48), Some("latin1_general_ci"));
        assert_eq!(Charset::collation_name(224), Some("utf8mb4_unicode_ci"));
        assert!(Charset::named("utf16").is_none());
    }
}
