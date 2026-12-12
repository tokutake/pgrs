//! A small backtracking regular expression engine covering the commonly
//! used part of PostgreSQL's POSIX ARE syntax (utils/adt/regexp.c).

use crate::error::{PgError, Result};

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class(Vec<ClassItem>, bool),
    Start,
    End,
    WordB,
    NotWordB,
    Group(Box<Node>, Option<usize>),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat { node: Box<Node>, min: usize, max: Option<usize>, greedy: bool },
    Backref(usize),
    /// Lookahead (?= ) / (?! )
    Look(Box<Node>, bool),
}

#[derive(Debug, Clone)]
enum ClassItem {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
    Posix(String, bool),
}

#[derive(Debug, Clone)]
pub struct Regex {
    node: Node,
    ngroups: usize,
    icase: bool,
}

fn rx_err(pat: &str, msg: &str) -> PgError {
    PgError::new("2201B", format!("invalid regular expression: {msg}")).with_detail(format!("pattern: {pat}")).with_context("")
}

struct Parser<'a> {
    c: Vec<char>,
    i: usize,
    ngroups: usize,
    pat: &'a str,
    icase_inline: bool,
}

impl Regex {
    pub fn new(pat: &str, icase: bool) -> Result<Regex> {
        let mut p = Parser { c: pat.chars().collect(), i: 0, ngroups: 0, pat, icase_inline: false };
        // embedded options "***:" / (?i) at the start
        let mut icase = icase;
        if pat.starts_with("(?i)") {
            p.i = 4;
            icase = true;
        }
        let node = p.alt()?;
        if p.i < p.c.len() {
            return Err(rx_err(pat, "parentheses () not balanced"));
        }
        let _ = p.icase_inline;
        Ok(Regex { node, ngroups: p.ngroups, icase })
    }

    pub fn ngroups(&self) -> usize {
        self.ngroups
    }

    /// Find the first match at or after char index `from`.
    /// Returns capture positions (char indexes) per group, group 0 = whole.
    pub fn find_at(&self, s: &[char], from: usize) -> Option<Vec<Option<(usize, usize)>>> {
        for start in from..=s.len() {
            let mut caps = vec![None; self.ngroups + 1];
            let steps = std::cell::Cell::new(0usize);
            if let Some(end) = self.m(&self.node, s, start, &mut caps, &steps, &mut |_, e, _| Some(e)) {
                caps[0] = Some((start, end));
                return Some(caps);
            }
        }
        None
    }

    pub fn is_match(&self, s: &str) -> bool {
        let chars: Vec<char> = s.chars().collect();
        self.find_at(&chars, 0).is_some()
    }

    fn eq(&self, a: char, b: char) -> bool {
        a == b || (self.icase && a.to_lowercase().eq(b.to_lowercase()))
    }

    // Continuation-passing matcher: `k(s, pos, caps)` returns the final end on success.
    fn m(
        &self,
        n: &Node,
        s: &[char],
        pos: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
        steps: &std::cell::Cell<usize>,
        k: &mut dyn FnMut(&[char], usize, &mut Vec<Option<(usize, usize)>>) -> Option<usize>,
    ) -> Option<usize> {
        steps.set(steps.get() + 1);
        if steps.get() > 5_000_000 {
            return None;
        }
        match n {
            Node::Char(c) => {
                if pos < s.len() && self.eq(s[pos], *c) {
                    k(s, pos + 1, caps)
                } else {
                    None
                }
            }
            Node::Any => {
                if pos < s.len() {
                    k(s, pos + 1, caps)
                } else {
                    None
                }
            }
            Node::Class(items, neg) => {
                if pos >= s.len() {
                    return None;
                }
                let c = s[pos];
                let mut hit = items.iter().any(|it| self.class_has(it, c));
                if self.icase && !hit {
                    let alt = if c.is_lowercase() { c.to_uppercase().next() } else { c.to_lowercase().next() };
                    if let Some(a) = alt {
                        hit = items.iter().any(|it| self.class_has(it, a));
                    }
                }
                if hit != *neg {
                    k(s, pos + 1, caps)
                } else {
                    None
                }
            }
            Node::Start => {
                if pos == 0 {
                    k(s, pos, caps)
                } else {
                    None
                }
            }
            Node::End => {
                if pos == s.len() {
                    k(s, pos, caps)
                } else {
                    None
                }
            }
            Node::WordB | Node::NotWordB => {
                let w = |c: char| c.is_alphanumeric() || c == '_';
                let before = pos > 0 && w(s[pos - 1]);
                let after = pos < s.len() && w(s[pos]);
                if (before != after) == matches!(n, Node::WordB) {
                    k(s, pos, caps)
                } else {
                    None
                }
            }
            Node::Group(inner, idx) => {
                let idx = *idx;
                let old = idx.map(|i| caps[i]);
                let r = self.m(inner, s, pos, caps, steps, &mut |s2, e, caps2| {
                    let saved = idx.map(|i| caps2[i]);
                    if let Some(i) = idx {
                        caps2[i] = Some((pos, e));
                    }
                    let r = k(s2, e, caps2);
                    if r.is_none() {
                        if let (Some(i), Some(sv)) = (idx, saved) {
                            caps2[i] = sv;
                        }
                    }
                    r
                });
                if r.is_none() {
                    if let (Some(i), Some(o)) = (idx, old) {
                        caps[i] = o;
                    }
                }
                r
            }
            Node::Cat(v) => self.cat(v, s, pos, caps, steps, k),
            Node::Alt(v) => {
                for a in v {
                    if let Some(r) = self.m(a, s, pos, caps, steps, k) {
                        return Some(r);
                    }
                }
                None
            }
            Node::Repeat { node, min, max, greedy } => self.rep(node, *min, *max, *greedy, 0, s, pos, caps, steps, k),
            Node::Backref(i) => {
                let Some(Some((a, b))) = caps.get(*i).copied() else { return None };
                let len = b - a;
                if pos + len <= s.len() && (0..len).all(|j| self.eq(s[a + j], s[pos + j])) {
                    k(s, pos + len, caps)
                } else {
                    None
                }
            }
            Node::Look(inner, positive) => {
                let mut c2 = caps.clone();
                let found = self.m(inner, s, pos, &mut c2, steps, &mut |_, e, _| Some(e)).is_some();
                if found == *positive {
                    k(s, pos, caps)
                } else {
                    None
                }
            }
        }
    }

    fn cat(
        &self,
        v: &[Node],
        s: &[char],
        pos: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
        steps: &std::cell::Cell<usize>,
        k: &mut dyn FnMut(&[char], usize, &mut Vec<Option<(usize, usize)>>) -> Option<usize>,
    ) -> Option<usize> {
        match v.split_first() {
            None => k(s, pos, caps),
            Some((first, rest)) => {
                self.m(first, s, pos, caps, steps, &mut |s2, e, caps2| self.cat(rest, s2, e, caps2, steps, k))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rep(
        &self,
        node: &Node,
        min: usize,
        max: Option<usize>,
        greedy: bool,
        count: usize,
        s: &[char],
        pos: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
        steps: &std::cell::Cell<usize>,
        k: &mut dyn FnMut(&[char], usize, &mut Vec<Option<(usize, usize)>>) -> Option<usize>,
    ) -> Option<usize> {
        let can_more = max.is_none_or(|m| count < m);
        let more = |caps: &mut Vec<Option<(usize, usize)>>, steps: &std::cell::Cell<usize>, k: &mut dyn FnMut(&[char], usize, &mut Vec<Option<(usize, usize)>>) -> Option<usize>| -> Option<usize> {
            if !can_more {
                return None;
            }
            self.m(node, s, pos, caps, steps, &mut |s2, e, caps2| {
                if e == pos && count >= min {
                    return None; // empty iteration: stop looping
                }
                self.rep(node, min, max, greedy, count + 1, s2, e, caps2, steps, k)
            })
        };
        if count < min {
            return more(caps, steps, k);
        }
        if greedy {
            if let Some(r) = more(caps, steps, k) {
                return Some(r);
            }
            k(s, pos, caps)
        } else {
            if let Some(r) = k(s, pos, caps) {
                return Some(r);
            }
            more(caps, steps, k)
        }
    }

    fn class_has(&self, it: &ClassItem, c: char) -> bool {
        match it {
            ClassItem::Range(a, b) => *a <= c && c <= *b,
            ClassItem::Digit(neg) => c.is_ascii_digit() != *neg,
            ClassItem::Word(neg) => (c.is_alphanumeric() || c == '_') != *neg,
            ClassItem::Space(neg) => c.is_whitespace() != *neg,
            ClassItem::Posix(name, neg) => {
                let r = match name.as_str() {
                    "alpha" => c.is_alphabetic(),
                    "digit" => c.is_ascii_digit(),
                    "alnum" => c.is_alphanumeric(),
                    "upper" => c.is_uppercase(),
                    "lower" => c.is_lowercase(),
                    "space" => c.is_whitespace(),
                    "punct" => c.is_ascii_punctuation(),
                    "xdigit" => c.is_ascii_hexdigit(),
                    "blank" => c == ' ' || c == '\t',
                    "cntrl" => c.is_control(),
                    "print" => !c.is_control(),
                    "graph" => !c.is_control() && !c.is_whitespace(),
                    _ => false,
                };
                r != *neg
            }
        }
    }
}

impl Parser<'_> {
    fn alt(&mut self) -> Result<Node> {
        let mut alts = vec![self.cat()?];
        while self.c.get(self.i) == Some(&'|') {
            self.i += 1;
            alts.push(self.cat()?);
        }
        Ok(if alts.len() == 1 { alts.pop().unwrap() } else { Node::Alt(alts) })
    }

    fn cat(&mut self) -> Result<Node> {
        let mut v = Vec::new();
        while let Some(&c) = self.c.get(self.i) {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            let atom = self.quant(atom)?;
            v.push(atom);
        }
        Ok(Node::Cat(v))
    }

    fn quant(&mut self, mut atom: Node) -> Result<Node> {
        loop {
            let (min, max) = match self.c.get(self.i) {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                Some('{') => {
                    // {n}, {n,}, {n,m}
                    let save = self.i;
                    self.i += 1;
                    let mut num = String::new();
                    while self.c.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
                        num.push(self.c[self.i]);
                        self.i += 1;
                    }
                    if num.is_empty() {
                        self.i = save;
                        return Ok(atom);
                    }
                    let lo: usize = num.parse().unwrap();
                    let hi = if self.c.get(self.i) == Some(&',') {
                        self.i += 1;
                        let mut n2 = String::new();
                        while self.c.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
                            n2.push(self.c[self.i]);
                            self.i += 1;
                        }
                        if n2.is_empty() { None } else { Some(n2.parse().unwrap()) }
                    } else {
                        Some(lo)
                    };
                    if self.c.get(self.i) != Some(&'}') {
                        return Err(rx_err(self.pat, "braces {} not balanced"));
                    }
                    if hi.is_some_and(|h| h < lo) {
                        return Err(rx_err(self.pat, "invalid repetition count(s)"));
                    }
                    (lo, hi)
                }
                _ => return Ok(atom),
            };
            self.i += 1;
            let greedy = if self.c.get(self.i) == Some(&'?') {
                self.i += 1;
                false
            } else {
                true
            };
            atom = Node::Repeat { node: Box::new(atom), min, max, greedy };
        }
    }

    fn atom(&mut self) -> Result<Node> {
        let c = self.c[self.i];
        self.i += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '(' => {
                let mut cap = true;
                let mut look = None;
                if self.c.get(self.i) == Some(&'?') {
                    match (self.c.get(self.i + 1), self.c.get(self.i + 2)) {
                        (Some(':'), _) => {
                            cap = false;
                            self.i += 2;
                        }
                        (Some('='), _) => {
                            look = Some(true);
                            self.i += 2;
                        }
                        (Some('!'), _) => {
                            look = Some(false);
                            self.i += 2;
                        }
                        _ => return Err(rx_err(self.pat, "quantifier operand invalid")),
                    }
                }
                let idx = if cap && look.is_none() {
                    self.ngroups += 1;
                    Some(self.ngroups)
                } else {
                    None
                };
                let inner = self.alt()?;
                if self.c.get(self.i) != Some(&')') {
                    return Err(rx_err(self.pat, "parentheses () not balanced"));
                }
                self.i += 1;
                match look {
                    Some(p) => Node::Look(Box::new(inner), p),
                    None => Node::Group(Box::new(inner), idx),
                }
            }
            '[' => self.class()?,
            '\\' => {
                let Some(&e) = self.c.get(self.i) else {
                    return Err(rx_err(self.pat, "invalid escape \\ sequence"));
                };
                self.i += 1;
                match e {
                    'd' => Node::Class(vec![ClassItem::Digit(false)], false),
                    'D' => Node::Class(vec![ClassItem::Digit(false)], true),
                    'w' => Node::Class(vec![ClassItem::Word(false)], false),
                    'W' => Node::Class(vec![ClassItem::Word(false)], true),
                    's' => Node::Class(vec![ClassItem::Space(false)], false),
                    'S' => Node::Class(vec![ClassItem::Space(false)], true),
                    'b' | 'y' => Node::WordB,
                    'B' | 'Y' => Node::NotWordB,
                    'A' => Node::Start,
                    'Z' => Node::End,
                    'n' => Node::Char('\n'),
                    't' => Node::Char('\t'),
                    'r' => Node::Char('\r'),
                    '1'..='9' => Node::Backref(e.to_digit(10).unwrap() as usize),
                    c => Node::Char(c),
                }
            }
            '*' | '+' | '?' => return Err(rx_err(self.pat, "quantifier operand invalid")),
            c => Node::Char(c),
        })
    }

    fn class(&mut self) -> Result<Node> {
        let mut neg = false;
        if self.c.get(self.i) == Some(&'^') {
            neg = true;
            self.i += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(&c) = self.c.get(self.i) else {
                return Err(rx_err(self.pat, "brackets [] not balanced"));
            };
            if c == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            if c == '[' && self.c.get(self.i + 1) == Some(&':') {
                let rest: String = self.c[self.i + 2..].iter().collect();
                if let Some(end) = rest.find(":]") {
                    let name = &rest[..end];
                    let (n, ng) = match name.strip_prefix('^') {
                        Some(x) => (x.to_string(), true),
                        None => (name.to_string(), false),
                    };
                    items.push(ClassItem::Posix(n, ng));
                    self.i += 2 + name.chars().count() + 2;
                    continue;
                }
            }
            let lo = if c == '\\' {
                self.i += 1;
                let Some(&e) = self.c.get(self.i) else {
                    return Err(rx_err(self.pat, "brackets [] not balanced"));
                };
                match e {
                    'd' => {
                        items.push(ClassItem::Digit(false));
                        self.i += 1;
                        continue;
                    }
                    'w' => {
                        items.push(ClassItem::Word(false));
                        self.i += 1;
                        continue;
                    }
                    's' => {
                        items.push(ClassItem::Space(false));
                        self.i += 1;
                        continue;
                    }
                    'n' => '\n',
                    't' => '\t',
                    x => x,
                }
            } else {
                c
            };
            self.i += 1;
            if self.c.get(self.i) == Some(&'-') && self.c.get(self.i + 1).is_some_and(|x| *x != ']') {
                let hi = self.c[self.i + 1];
                self.i += 2;
                if hi < lo {
                    return Err(rx_err(self.pat, "invalid character range"));
                }
                items.push(ClassItem::Range(lo, hi));
            } else {
                items.push(ClassItem::Range(lo, lo));
            }
        }
        Ok(Node::Class(items, neg))
    }
}

/// Expand `\1`..`\9`, `\&` in a replacement string.
pub fn expand_replacement(repl: &str, s: &[char], caps: &[Option<(usize, usize)>]) -> String {
    let mut out = String::new();
    let rc: Vec<char> = repl.chars().collect();
    let mut i = 0;
    while i < rc.len() {
        if rc[i] == '\\' && i + 1 < rc.len() {
            let n = rc[i + 1];
            if n.is_ascii_digit() {
                let g = n.to_digit(10).unwrap() as usize;
                if let Some(Some((a, b))) = caps.get(g) {
                    out.extend(&s[*a..*b]);
                }
                i += 2;
                continue;
            }
            if n == '&' {
                if let Some(Some((a, b))) = caps.first() {
                    out.extend(&s[*a..*b]);
                }
                i += 2;
                continue;
            }
            out.push(n);
            i += 2;
            continue;
        }
        out.push(rc[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, s: &str) -> bool {
        Regex::new(p, false).unwrap().is_match(s)
    }

    #[test]
    fn basics() {
        assert!(m("b", "abc"));
        assert!(m("^a.c$", "abc"));
        assert!(!m("^a.c$", "abcd"));
        assert!(m("a+b*c?", "aaab"));
        assert!(m("(foo|bar)baz", "xbarbaz"));
        assert!(m("^[a-c]{2,3}$", "abc"));
        assert!(m("\\d+", "ab12"));
        assert!(m("(a)\\1", "aa"));
        assert!(!m("^[^0-9]+$", "ab1"));
        assert!(m("[[:alpha:]]+@", "me@x"));
    }

    #[test]
    fn replace() {
        let re = Regex::new("(\\w+)@(\\w+)", false).unwrap();
        let s: Vec<char> = "bob@home".chars().collect();
        let caps = re.find_at(&s, 0).unwrap();
        assert_eq!(expand_replacement("\\2-\\1", &s, &caps), "home-bob");
    }
}
