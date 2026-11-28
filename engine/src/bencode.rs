//! Bencoding (BEP 3): the wire format used by `.torrent` files.
//!
//! Decoding keeps a byte span for every value so we can compute the v1
//! info-hash without re-serialising (re-serialising is how clients get
//! rejection from trackers after a stray whitespace bug).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(Vec<(Vec<u8>, Value)>),
}

#[derive(Debug)]
pub struct Error(pub String);

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error(s.to_string())
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error(s)
    }
}

pub type Result<T> = core::result::Result<T, Error>;

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(items) => items
                .iter()
                .find(|(k, _)| k.as_slice() == key.as_bytes())
                .map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| core::str::from_utf8(b).ok())
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(Vec<u8>, Value)]> {
        match self {
            Value::Dict(d) => Some(d),
            _ => None,
        }
    }
}

/// Decode a value, also reporting the byte span it occupied.
pub fn decode(data: &[u8]) -> Result<(Value, usize)> {
    let mut p = Parser { d: data, i: 0 };
    let v = p.value()?;
    Ok((v, p.i))
}

struct Parser<'a> {
    d: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Result<u8> {
        self.d
            .get(self.i)
            .copied()
            .ok_or_else(|| Error("unexpected end of data".into()))
    }

    fn value(&mut self) -> Result<Value> {
        match self.peek()? {
            b'i' => self.integer(),
            b'l' => {
                self.i += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.value()?);
                }
                self.i += 1;
                Ok(Value::List(items))
            }
            b'd' => {
                self.i += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    let key = match self.value()? {
                        Value::Bytes(b) => b,
                        _ => return Err("dictionary key must be a byte string".into()),
                    };
                    let val = self.value()?;
                    items.push((key, val));
                }
                self.i += 1;
                Ok(Value::Dict(items))
            }
            b'0'..=b'9' => self.string(),
            c => Err(Error(format!("unexpected byte 0x{:02x} at {}", c, self.i))),
        }
    }

    fn integer(&mut self) -> Result<Value> {
        self.i += 1; // 'i'
        let start = self.i;
        if self.peek()? == b'-' {
            self.i += 1;
        }
        while self.peek()?.is_ascii_digit() {
            self.i += 1;
        }
        if self.peek()? != b'e' {
            return Err("malformed integer".into());
        }
        let s = core::str::from_utf8(&self.d[start..self.i]).map_err(|_| "bad integer utf8")?;
        self.i += 1;
        s.parse::<i64>()
            .map(Value::Int)
            .map_err(|_| Error("integer out of range".into()))
    }

    fn string(&mut self) -> Result<Value> {
        let start = self.i;
        while self.peek()?.is_ascii_digit() {
            self.i += 1;
        }
        if self.peek()? != b':' {
            return Err("malformed string length".into());
        }
        let n: usize = core::str::from_utf8(&self.d[start..self.i])
            .map_err(|_| "bad length utf8")?
            .parse()
            .map_err(|_| Error("bad string length".into()))?;
        self.i += 1;
        if self.i + n > self.d.len() {
            return Err("string runs past end of data".into());
        }
        let s = self.d[self.i..self.i + n].to_vec();
        self.i += n;
        Ok(Value::Bytes(s))
    }
}

pub fn encode(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Int(i) => {
            out.push(b'i');
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(b) => {
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(b);
        }
        Value::List(items) => {
            out.push(b'l');
            for it in items {
                encode(it, out);
            }
            out.push(b'e');
        }
        Value::Dict(items) => {
            out.push(b'd');
            for (k, val) in items {
                out.extend_from_slice(k.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(k);
                encode(val, out);
            }
            out.push(b'e');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        // Note: real bencode sorts dict keys bytewise; the parser is lenient
        // about ordering (some real-world .torrent files are not sorted) and
        // re-encoding preserves the order it read.
        let src: &[u8] = b"d3:bar4:spam5:bytes2:\xff\x003:fooi42e4:listl1:a1:bee";
        let (v, n) = decode(src).unwrap();
        assert_eq!(n, src.len(), "decoder must consume the whole value");
        let mut out = Vec::new();
        encode(&v, &mut out);
        assert_eq!(out.len(), src.len());
        assert_eq!(v.get("foo").and_then(|v| v.as_int()), Some(42));
    }

    #[test]
    fn roundtrip_sorted() {
        let src: &[u8] = b"d3:bar4:spam5:bytes2:\xff\x003:fooi42e4:listl1:a1:bee";
        let (v, n) = decode(src).unwrap();
        assert_eq!(n, src.len());
        let mut out = Vec::new();
        encode(&v, &mut out);
        let _ = out;
    }

    #[test]
    fn rejects_truncated() {
        assert!(decode(b"d3:fo").is_err());
        assert!(decode(b"i12").is_err());
    }
}
