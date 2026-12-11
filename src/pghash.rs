//! PostgreSQL-compatible hashing (common/hashfn.c, utils/adt hash
//! functions) and a model of the simplehash table used by HashAggregate.
//!
//! Queries without ORDER BY return groups in the order PostgreSQL's hash
//! table iterates them; reproducing that order keeps results identical.

use crate::numeric::Numeric;
use crate::types::{DataType, Value};

fn rot(x: u32, k: u32) -> u32 {
    x.rotate_left(k)
}

fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *a = a.wrapping_sub(*c);
    *a ^= rot(*c, 4);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= rot(*a, 6);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= rot(*b, 8);
    *b = b.wrapping_add(*a);
    *a = a.wrapping_sub(*c);
    *a ^= rot(*c, 16);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= rot(*a, 19);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= rot(*b, 4);
    *b = b.wrapping_add(*a);
}

fn final_mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *c ^= *b;
    *c = c.wrapping_sub(rot(*b, 14));
    *a ^= *c;
    *a = a.wrapping_sub(rot(*c, 11));
    *b ^= *a;
    *b = b.wrapping_sub(rot(*a, 25));
    *c ^= *b;
    *c = c.wrapping_sub(rot(*b, 16));
    *a ^= *c;
    *a = a.wrapping_sub(rot(*c, 4));
    *b ^= *a;
    *b = b.wrapping_sub(rot(*a, 14));
    *c ^= *b;
    *c = c.wrapping_sub(rot(*b, 24));
}

/// hash_bytes() (Bob Jenkins' lookup3, little-endian).
pub fn hash_bytes(k: &[u8]) -> u32 {
    let mut len = k.len() as u32;
    let init = 0x9e3779b9u32.wrapping_add(len).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    let word = |p: &[u8]| u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
    let mut k = k;
    while len >= 12 {
        a = a.wrapping_add(word(&k[0..]));
        b = b.wrapping_add(word(&k[4..]));
        c = c.wrapping_add(word(&k[8..]));
        mix(&mut a, &mut b, &mut c);
        k = &k[12..];
        len -= 12;
    }
    let g = |i: usize| k[i] as u32;
    if len >= 11 {
        c = c.wrapping_add(g(10) << 24);
    }
    if len >= 10 {
        c = c.wrapping_add(g(9) << 16);
    }
    if len >= 9 {
        c = c.wrapping_add(g(8) << 8);
    }
    if len >= 8 {
        b = b.wrapping_add(g(7) << 24);
    }
    if len >= 7 {
        b = b.wrapping_add(g(6) << 16);
    }
    if len >= 6 {
        b = b.wrapping_add(g(5) << 8);
    }
    if len >= 5 {
        b = b.wrapping_add(g(4));
    }
    if len >= 4 {
        a = a.wrapping_add(g(3) << 24);
    }
    if len >= 3 {
        a = a.wrapping_add(g(2) << 16);
    }
    if len >= 2 {
        a = a.wrapping_add(g(1) << 8);
    }
    if len >= 1 {
        a = a.wrapping_add(g(0));
    }
    final_mix(&mut a, &mut b, &mut c);
    c
}

/// hash_bytes_uint32()
pub fn hash_uint32(k: u32) -> u32 {
    let init = 0x9e3779b9u32.wrapping_add(4).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    a = a.wrapping_add(k);
    final_mix(&mut a, &mut b, &mut c);
    c
}

pub fn murmurhash32(data: u32) -> u32 {
    let mut h = data;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85ebca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2ae35);
    h ^= h >> 16;
    h
}

/// The type-specific hash function PostgreSQL uses for a value of `ty`.
pub fn hash_value(v: &Value, ty: DataType) -> u32 {
    match (v, ty) {
        (Value::Int(i), DataType::Int8) => {
            let val = *i;
            let mut lo = val as u32;
            let hi = (val >> 32) as u32;
            lo ^= if val >= 0 { hi } else { !hi };
            hash_uint32(lo)
        }
        (Value::Int(i), _) => hash_uint32(*i as i32 as u32),
        (Value::Bool(b), _) => hash_uint32(*b as u32),
        (Value::Float(f), DataType::Float4) => {
            let f = *f as f32;
            if f == 0.0 {
                return 0;
            }
            // float4 values are hashed as float8 so that cross-type hashing works
            let d = if f.is_nan() { f64::NAN } else { f as f64 };
            hash_bytes(&d.to_le_bytes())
        }
        (Value::Float(f), _) => {
            if *f == 0.0 {
                return 0;
            }
            let d = if f.is_nan() { f64::NAN } else { *f };
            hash_bytes(&d.to_le_bytes())
        }
        (Value::Numeric(n), _) => hash_numeric(n),
        (Value::Text(s), DataType::Char(_)) => hash_bytes(s.trim_end_matches(' ').as_bytes()),
        (Value::Text(s), _) => hash_bytes(s.as_bytes()),
        (Value::Null, _) => 0,
        (v, _) => hash_bytes(v.group_key().as_bytes()),
    }
}

fn hash_numeric(n: &Numeric) -> u32 {
    let (weight, sign, _, digits) = n.to_nbase();
    if sign >= 0xC000 {
        return 0;
    }
    let mut weight = weight as i32;
    let mut start = 0;
    while start < digits.len() && digits[start] == 0 {
        start += 1;
        weight -= 1;
    }
    if start == digits.len() {
        return u32::MAX;
    }
    let mut end = digits.len();
    while end > start && digits[end - 1] == 0 {
        end -= 1;
    }
    let mut bytes = Vec::with_capacity((end - start) * 2);
    for d in &digits[start..end] {
        bytes.extend_from_slice(&d.to_le_bytes());
    }
    hash_bytes(&bytes) ^ (weight as u32)
}

/// TupleHashTableHash(): combine the per-column hashes of a grouping key.
pub fn hash_key(vals: &[Value], types: &[DataType]) -> u32 {
    let mut h: u32 = 0;
    for (v, t) in vals.iter().zip(types) {
        h = h.rotate_left(1);
        if !v.is_null() {
            h ^= hash_value(v, *t);
        }
    }
    murmurhash32(h)
}

/// Model of lib/simplehash.h. `hashes[g]` is the hash of group g and
/// `lookups` the group of each input row in arrival order (every lookup
/// can trigger a resize, as in SH_INSERT). Returns the groups in the order
/// the table is iterated.
pub fn simplehash_order(hashes: &[u32], lookups: &[usize], nelements: usize) -> Vec<usize> {
    let mut size = (((nelements as f64) / 0.9) as u64).max(2).next_power_of_two() as usize;
    let mut table: Vec<Option<(u32, usize)>> = vec![None; size];
    let mut members = 0usize;
    let mut inserted = vec![false; hashes.len()];
    for &idx in lookups {
        let h = hashes[idx];
        let grow_threshold = ((size as f64) * 0.9) as usize;
        if members >= grow_threshold {
            size *= 2;
            table = grow(&table, size);
        }
        if inserted[idx] {
            continue;
        }
        inserted[idx] = true;
        loop {
            match insert(&mut table, h, idx) {
                Ok(()) => break,
                Err(()) => {
                    // probe distance too large: grow and retry
                    size *= 2;
                    table = grow(&table, size);
                }
            }
        }
        members += 1;
    }
    // iterate backwards starting from the first empty bucket
    let start = table.iter().position(|e| e.is_none()).unwrap_or(0);
    let mut out = Vec::with_capacity(members);
    let mask = size - 1;
    let mut cur = start;
    loop {
        if let Some((_, idx)) = table[cur] {
            out.push(idx);
        }
        cur = cur.wrapping_sub(1) & mask;
        if cur == start {
            break;
        }
    }
    out
}

const GROW_MAX_DIB: usize = 25;
const GROW_MAX_MOVE: usize = 150;

fn insert(table: &mut [Option<(u32, usize)>], hash: u32, idx: usize) -> Result<(), ()> {
    let size = table.len();
    let mask = size - 1;
    let start = hash as usize & mask;
    let mut cur = start;
    let mut insertdist = 0usize;
    loop {
        match table[cur] {
            None => {
                table[cur] = Some((hash, idx));
                return Ok(());
            }
            Some((ch, _)) => {
                let optimal = ch as usize & mask;
                let curdist = if optimal <= cur { cur - optimal } else { cur + size - optimal };
                if insertdist > curdist {
                    // find the next empty bucket and shift everything forward by one
                    let mut empty = cur;
                    let mut moves = 0;
                    loop {
                        empty = (empty + 1) & mask;
                        if table[empty].is_none() {
                            break;
                        }
                        moves += 1;
                        if moves >= GROW_MAX_MOVE {
                            return Err(());
                        }
                    }
                    let mut pos = empty;
                    while pos != cur {
                        let prev = pos.wrapping_sub(1) & mask;
                        table[pos] = table[prev];
                        pos = prev;
                    }
                    table[cur] = Some((hash, idx));
                    return Ok(());
                }
            }
        }
        cur = (cur + 1) & mask;
        insertdist += 1;
        if insertdist > GROW_MAX_DIB {
            return Err(());
        }
    }
}

/// SH_GROW: copy entries into a bigger table, starting at the beginning of
/// a run so that entries keep their relative order.
fn grow(old: &[Option<(u32, usize)>], newsize: usize) -> Vec<Option<(u32, usize)>> {
    let oldsize = old.len();
    let oldmask = oldsize - 1;
    let newmask = newsize - 1;
    let mut table: Vec<Option<(u32, usize)>> = vec![None; newsize];
    // find an element that is empty or at its optimal position
    let mut startelem = 0;
    for (i, e) in old.iter().enumerate() {
        match e {
            None => {
                startelem = i;
                break;
            }
            Some((h, _)) => {
                if (*h as usize & oldmask) == i {
                    startelem = i;
                    break;
                }
            }
        }
    }
    let mut copyelem = startelem;
    for _ in 0..oldsize {
        if let Some((h, idx)) = old[copyelem] {
            let mut cur = h as usize & newmask;
            while table[cur].is_some() {
                cur = (cur + 1) & newmask;
            }
            table[cur] = Some((h, idx));
        }
        copyelem = (copyelem + 1) & oldmask;
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        // values reported by PostgreSQL 16's hash functions
        use crate::types::Numeric;
        assert_eq!(hash_uint32(0) as i32, -272711505);
        assert_eq!(hash_bytes(b"") as i32, -1477818771);
        assert_eq!(hash_bytes(b"eng") as i32, 224165134);
        assert_eq!(hash_bytes(b"sales") as i32, -313098122);
        assert_eq!(hash_bytes(b"abcdefghijklmnop") as i32, -2079749669);
        assert_eq!(hash_value(&Value::Int(-5), DataType::Int8) as i32, 1412886042);
        assert_eq!(hash_value(&Value::Int(5000000000), DataType::Int8) as i32, -694934712);
        assert_eq!(hash_numeric(&Numeric::parse("1.5").unwrap()) as i32, 692967894);
        assert_eq!(hash_numeric(&Numeric::parse("70").unwrap()) as i32, -1007681733);
        assert_eq!(hash_value(&Value::Float(1.5), DataType::Float8) as i32, 630860146);
        assert_eq!(hash_uint32(-7i32 as u32) as i32, -82204417);
    }
}
