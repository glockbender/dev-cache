//! Reads a few top-level strings of the hook's input and skips the rest.
//!
//! The input is the agent's: a fraction, a huge number, a surrogate cut in
//! half or deep nesting in a field the hook does not use must not silence
//! it. [`Json`] stays strict, for dev-cache's own files.

use crate::json::Json;

/// The strings `keys` name at the top level of the object `data`: `None`
/// for a key that is missing or holds anything but a string this reads.
/// `None` for all when `data` is no object that ends. What it skips is not
/// checked.
pub fn strings<const N: usize>(data: &[u8], keys: [&str; N]) -> Option<[Option<String>; N]> {
    let mut found = [const { None }; N];
    let mut s = Skim { data, pos: 0 };
    s.expect(b'{')?;
    if s.peek_after_space()? == b'}' {
        s.pos += 1;
        return s.ended().then_some(found);
    }
    loop {
        s.space();
        let key = s.string()?;
        s.expect(b':')?;
        let text = s.peek_after_space()? == b'"';
        let value = s.value()?;
        for (name, slot) in keys.iter().zip(&mut found) {
            if text && slot.is_none() && key == format!("\"{name}\"").as_bytes() {
                *slot = std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| Json::parse(v).ok())
                    .and_then(|v| v.as_str().map(str::to_owned));
            }
        }
        let next = s.peek_after_space()?;
        s.pos += 1;
        match next {
            b',' => {}
            b'}' => return s.ended().then_some(found),
            _ => return None,
        }
    }
}

struct Skim<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Skim<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn space(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    fn peek_after_space(&mut self) -> Option<u8> {
        self.space();
        self.peek()
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        let here = self.peek_after_space()? == byte;
        self.pos += 1;
        here.then_some(())
    }

    fn ended(&mut self) -> bool {
        self.peek_after_space().is_none()
    }

    /// The string that starts here, quotes included, as it is written.
    fn string(&mut self) -> Option<&'a [u8]> {
        let start = self.pos;
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        loop {
            match self.peek()? {
                b'"' => {
                    self.pos += 1;
                    return self.data.get(start..self.pos);
                }
                b'\\' => self.pos += 2,
                _ => self.pos += 1,
            }
        }
    }

    /// The value that starts here, as it is written. Brackets are counted,
    /// not matched by kind, and without recursion, so any depth will do.
    fn value(&mut self) -> Option<&'a [u8]> {
        let start = self.pos;
        let mut depth = 0_usize;
        loop {
            match self.peek()? {
                b'"' => {
                    self.string()?;
                }
                b'{' | b'[' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    self.pos += 1;
                }
                b'}' | b']' | b',' if depth == 0 => return None,
                _ => self.pos += 1,
            }
            if depth == 0 {
                // A number or a word ends where the next mark begins.
                while self
                    .data
                    .get(start)
                    .is_some_and(|b| !matches!(b, b'"' | b'{' | b'['))
                    && !matches!(self.peek()?, b',' | b'}' | b']')
                {
                    self.pos += 1;
                }
                return self.data.get(start..self.pos);
            }
        }
    }
}
