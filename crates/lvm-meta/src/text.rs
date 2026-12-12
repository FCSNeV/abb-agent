//! The text format of LVM metadata (lvm2 `libdm-config.c`): sections `name { … }` holding
//! `key = value`, where a value is an integer, a float, a string or an array of those, and `#`
//! starts a comment.

use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Value>),
}

/// A section (the whole text is one) or a value.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Section(Vec<(String, Node)>),
    Value(Value),
}

impl Node {
    /// Entries of a section, in order (none for a value).
    pub fn entries(&self) -> &[(String, Node)] {
        match self {
            Node::Section(e) => e,
            Node::Value(_) => &[],
        }
    }

    pub fn get(&self, key: &str) -> Option<&Node> {
        self.entries().iter().find(|(k, _)| k == key).map(|(_, n)| n)
    }

    pub fn section(&self, key: &str) -> Option<&Node> {
        self.get(key).filter(|n| matches!(n, Node::Section(_)))
    }

    pub fn value(&self, key: &str) -> Option<&Value> {
        match self.get(key)? {
            Node::Value(v) => Some(v),
            Node::Section(_) => None,
        }
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        match self.value(key)? {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.value(key)? {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn array(&self, key: &str) -> Option<&[Value]> {
        match self.value(key)? {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The strings of an array such as `status = ["READ", "WRITE"]` (empty if missing).
    pub fn strings(&self, key: &str) -> Vec<&str> {
        self.array(key)
            .unwrap_or_default()
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Int(i64),
    Float(f64),
    Eq,
    SectionB,
    SectionE,
    ArrayB,
    ArrayE,
    Comma,
    Eof,
}

struct Lexer<'a> {
    b: &'a [u8],
    pos: usize,
    line: usize,
}

fn is_special(c: u8) -> bool {
    matches!(c, b'{' | b'}' | b'[' | b']' | b'=' | b',' | b'"' | b'\'' | b'#')
}

impl Lexer<'_> {
    fn err(&self, what: &str) -> Error {
        Error::Format(format!("metadata text, line {}: {what}", self.line))
    }

    fn skip_space(&mut self) {
        while let Some(&c) = self.b.get(self.pos) {
            if c == b'#' {
                while self.b.get(self.pos).is_some_and(|&c| c != b'\n') {
                    self.pos += 1;
                }
            } else if c.is_ascii_whitespace() {
                if c == b'\n' {
                    self.line += 1;
                }
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn text(&self, s: usize, e: usize) -> Result<String> {
        String::from_utf8(self.b[s..e].to_vec()).map_err(|_| self.err("not UTF-8"))
    }

    /// `value`: a number may come next (after `=`, `[` or `,`); elsewhere a word starting with
    /// a digit is a name.
    fn next(&mut self, value: bool) -> Result<Tok> {
        self.skip_space();
        let Some(&c) = self.b.get(self.pos) else { return Ok(Tok::Eof) };
        let single = match c {
            b'{' => Some(Tok::SectionB),
            b'}' => Some(Tok::SectionE),
            b'[' => Some(Tok::ArrayB),
            b']' => Some(Tok::ArrayE),
            b',' => Some(Tok::Comma),
            b'=' => Some(Tok::Eq),
            _ => None,
        };
        if let Some(t) = single {
            self.pos += 1;
            return Ok(t);
        }
        match c {
            b'"' => {
                let mut out = Vec::new();
                self.pos += 1;
                loop {
                    match self.b.get(self.pos) {
                        None => return Err(self.err("unterminated string")),
                        Some(b'"') => break,
                        Some(b'\\') if self.pos + 1 < self.b.len() => {
                            out.push(self.b[self.pos + 1]);
                            self.pos += 2;
                        }
                        Some(&c) => {
                            if c == b'\n' {
                                self.line += 1;
                            }
                            out.push(c);
                            self.pos += 1;
                        }
                    }
                }
                self.pos += 1;
                String::from_utf8(out).map(Tok::Str).map_err(|_| self.err("not UTF-8"))
            }
            b'\'' => {
                let s = self.pos + 1;
                let e = s + self.b[s..].iter().position(|&c| c == b'\'').ok_or_else(|| self.err("unterminated string"))?;
                self.pos = e + 1;
                self.text(s, e).map(Tok::Str)
            }
            b'0'..=b'9' | b'+' | b'-' | b'.' if value => {
                let s = self.pos;
                self.pos += 1;
                while self.b.get(self.pos).is_some_and(|c| c.is_ascii_digit() || *c == b'.') {
                    self.pos += 1;
                }
                let t = self.text(s, self.pos)?;
                if t.contains('.') {
                    t.parse().map(Tok::Float).map_err(|_| self.err(&format!("bad number {t:?}")))
                } else {
                    t.parse().map(Tok::Int).map_err(|_| self.err(&format!("bad number {t:?}")))
                }
            }
            _ => {
                let s = self.pos;
                while self.b.get(self.pos).is_some_and(|&c| !c.is_ascii_whitespace() && !is_special(c)) {
                    self.pos += 1;
                }
                if self.pos == s {
                    return Err(self.err(&format!("unexpected {:?}", c as char)));
                }
                self.text(s, self.pos).map(Tok::Ident)
            }
        }
    }
}

/// Parses metadata text into its top section. A trailing NUL (LVM stores one after the text in
/// the metadata area) ends it.
pub fn parse(text: &[u8]) -> Result<Node> {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    let mut lx = Lexer { b: &text[..end], pos: 0, line: 1 };
    section(&mut lx, true)
}

fn section(lx: &mut Lexer, top: bool) -> Result<Node> {
    let mut entries: Vec<(String, Node)> = Vec::new();
    loop {
        let key = match lx.next(false)? {
            Tok::Ident(k) => k,
            Tok::Eof if top => break,
            Tok::SectionE if !top => break,
            Tok::Eof => return Err(lx.err("unterminated section")),
            t => return Err(lx.err(&format!("expected a name, found {t:?}"))),
        };
        let node = match lx.next(false)? {
            Tok::Eq => Node::Value(value(lx)?),
            Tok::SectionB => section(lx, false)?,
            t => return Err(lx.err(&format!("expected = or {{ after {key:?}, found {t:?}"))),
        };
        if entries.iter().any(|(k, _)| *k == key) {
            return Err(lx.err(&format!("{key:?} appears twice")));
        }
        entries.push((key, node));
    }
    Ok(Node::Section(entries))
}

fn scalar(t: Tok, lx: &Lexer) -> Result<Value> {
    match t {
        Tok::Int(i) => Ok(Value::Int(i)),
        Tok::Float(f) => Ok(Value::Float(f)),
        Tok::Str(s) => Ok(Value::Str(s)),
        t => Err(lx.err(&format!("expected a value, found {t:?}"))),
    }
}

fn value(lx: &mut Lexer) -> Result<Value> {
    match lx.next(true)? {
        Tok::ArrayB => {
            let mut items = Vec::new();
            loop {
                match lx.next(true)? {
                    Tok::ArrayE => break,
                    t => items.push(scalar(t, lx)?),
                }
                match lx.next(false)? {
                    Tok::Comma => {}
                    Tok::ArrayE => break,
                    t => return Err(lx.err(&format!("expected , or ] in an array, found {t:?}"))),
                }
            }
            Ok(Value::Array(items))
        }
        t => scalar(t, lx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_sections_and_comments() {
        let t = b"vg-1 {\nid = \"abc\"\nseqno = 12\textent_size = 8192\t# 4 Megabytes\n\
                  status = [\"READ\", \"WRITE\"]\nflags = []\nratio = 1.5\nneg = -3\n\
                  stripes = [\n\"pv0\", 0\n]\nlvs {\n2nd.lv+x_y {\nname = 'q\"uoted'\n}\n}\n}\n\
                  # trailing comment\ncontents = \"Text Format Volume Group\"\nversion = 1\n\0garbage";
        let root = parse(t).unwrap();
        let vg = root.section("vg-1").unwrap();
        assert_eq!(vg.str("id"), Some("abc"));
        assert_eq!(vg.int("seqno"), Some(12));
        assert_eq!(vg.int("extent_size"), Some(8192));
        assert_eq!(vg.strings("status"), ["READ", "WRITE"]);
        assert_eq!(vg.array("flags"), Some(&[][..]));
        assert_eq!(vg.value("ratio"), Some(&Value::Float(1.5)));
        assert_eq!(vg.int("neg"), Some(-3));
        assert_eq!(vg.array("stripes").unwrap(), [Value::Str("pv0".into()), Value::Int(0)]);
        // A name may start with a digit, and hold dots, pluses and underscores.
        assert_eq!(vg.section("lvs").unwrap().section("2nd.lv+x_y").unwrap().str("name"), Some("q\"uoted"));
        assert_eq!(root.int("version"), Some(1));
        assert_eq!(root.entries().len(), 3);
    }

    #[test]
    fn escapes() {
        let root = parse(br#"description = "a \"b\" \\ c""#).unwrap();
        assert_eq!(root.str("description"), Some(r#"a "b" \ c"#));
    }

    #[test]
    fn errors() {
        for bad in [
            &b"a {"[..],
            b"a = ",
            b"a = [1, 2",
            b"a = \"x",
            b"a b",
            b"}",
            b"a = 1\na = 2",
            b"a = [1 2]",
            b"a = 1.2.3",
        ] {
            assert!(matches!(parse(bad), Err(Error::Format(_))), "{:?}", String::from_utf8_lossy(bad));
        }
    }
}
