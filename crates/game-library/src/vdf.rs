//! Minimal parser for Valve's text KeyValues ("VDF") format as used by
//! `libraryfolders.vdf` and `appmanifest_*.acf`: quoted keys/values, nested
//! `{}` blocks, `//` comments, `\\` and `\"` escapes.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Obj(Obj),
}

/// Keys are matched case-insensitively (Valve files vary in case).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Obj(pub Vec<(String, Value)>);

impl Obj {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
    }
    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Str(s) => Some(s),
            Value::Obj(_) => None,
        }
    }
    pub fn obj(&self, key: &str) -> Option<&Obj> {
        match self.get(key)? {
            Value::Obj(o) => Some(o),
            Value::Str(_) => None,
        }
    }
    pub fn entries(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.0
            .iter()
            .filter_map(|(k, v)| match v {
                Value::Str(s) => Some((k.to_ascii_lowercase(), s.clone())),
                _ => None,
            })
            .collect()
    }
}

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

#[derive(Debug, PartialEq)]
enum Tok {
    Str(String),
    Open,
    Close,
}

impl Lexer<'_> {
    fn next(&mut self) -> Option<Result<Tok, String>> {
        loop {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
            if self.s[self.i..].starts_with(b"//") {
                while self.i < self.s.len() && self.s[self.i] != b'\n' {
                    self.i += 1;
                }
                continue;
            }
            break;
        }
        let c = *self.s.get(self.i)?;
        self.i += 1;
        Some(match c {
            b'{' => Ok(Tok::Open),
            b'}' => Ok(Tok::Close),
            b'"' => {
                let mut out = Vec::new();
                loop {
                    let Some(&c) = self.s.get(self.i) else { return Some(Err("unterminated string".into())) };
                    self.i += 1;
                    match c {
                        b'"' => break,
                        b'\\' => {
                            let e = *self.s.get(self.i).unwrap_or(&b'\\');
                            self.i += 1;
                            out.push(match e {
                                b'n' => b'\n',
                                b't' => b'\t',
                                other => other,
                            });
                        }
                        _ => out.push(c),
                    }
                }
                Ok(Tok::Str(String::from_utf8_lossy(&out).into_owned()))
            }
            _ => {
                // Unquoted token (rare): read until whitespace or brace.
                let start = self.i - 1;
                while self.i < self.s.len() && !self.s[self.i].is_ascii_whitespace() && !b"{}\"".contains(&self.s[self.i]) {
                    self.i += 1;
                }
                Ok(Tok::Str(String::from_utf8_lossy(&self.s[start..self.i]).into_owned()))
            }
        })
    }
}

fn parse_obj(lx: &mut Lexer<'_>, nested: bool) -> Result<Obj, String> {
    let mut obj = Obj::default();
    loop {
        match lx.next() {
            None if !nested => return Ok(obj),
            None => return Err("unexpected end of file".into()),
            Some(Err(e)) => return Err(e),
            Some(Ok(Tok::Close)) if nested => return Ok(obj),
            Some(Ok(Tok::Close)) => return Err("unbalanced '}'".into()),
            Some(Ok(Tok::Open)) => return Err("'{' without key".into()),
            Some(Ok(Tok::Str(key))) => match lx.next() {
                Some(Ok(Tok::Str(v))) => obj.0.push((key, Value::Str(v))),
                Some(Ok(Tok::Open)) => obj.0.push((key, Value::Obj(parse_obj(lx, true)?))),
                Some(Ok(Tok::Close)) | None => return Err(format!("key {key:?} without value")),
                Some(Err(e)) => return Err(e),
            },
        }
    }
}

pub fn parse(text: &str) -> Result<Obj, String> {
    parse_obj(&mut Lexer { s: text.as_bytes(), i: 0 }, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_with_comments_and_escapes() {
        let t = r#"
        // comment
        "libraryfolders"
        {
            "0"
            {
                "path"		"C:\\Program Files (x86)\\Steam"
                "apps" { "730" "123" }
            }
            "1" { "path" "D:\\SteamLibrary" "label" "say \"hi\"" }
        }"#;
        let o = parse(t).unwrap();
        let lf = o.obj("LibraryFolders").unwrap();
        assert_eq!(lf.obj("0").unwrap().str("path"), Some(r"C:\Program Files (x86)\Steam"));
        assert_eq!(lf.obj("1").unwrap().str("label"), Some(r#"say "hi""#));
        assert_eq!(lf.obj("0").unwrap().obj("apps").unwrap().str("730"), Some("123"));
    }

    #[test]
    fn errors_on_garbage() {
        assert!(parse(r#""a" { "b" "c" "#).is_err());
        assert!(parse("}").is_err());
    }
}
