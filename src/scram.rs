//! SCRAM-SHA-256 password authentication (RFC 5802 / RFC 7677), server side.

use crate::sha256::{hmac_sha256, sha256};

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = B64.iter().position(|x| *x == c)? as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut s = salt.to_vec();
    s.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &s);
    let mut t = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (a, b) in t.iter_mut().zip(u) {
            *a ^= b;
        }
    }
    t
}

/// Random bytes from the operating system (falls back to a clock-seeded mix).
pub fn random_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut v = vec![0u8; n];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut v)).is_ok() {
        return v;
    }
    let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
    for b in v.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    v
}

/// What the server keeps to verify a password, as PostgreSQL stores in
/// pg_authid (`SCRAM-SHA-256$<iter>:<salt>$<StoredKey>:<ServerKey>`).
///
/// It is derived once per server. Deriving it is the expensive part of
/// SCRAM (PBKDF2, 4096 HMAC-SHA-256 iterations, about 4 ms of CPU), and it
/// used to run on every login: a reconnect storm after scaling out (every
/// new application instance opening its pool at once) then cost the server
/// 4 ms of CPU per connection, enough to saturate every core and stall the
/// queries already running. Verifying a login with the secret takes a few
/// HMACs. The client still derives the salted password itself, so it costs
/// the clients what it always did, not the server.
#[derive(Clone)]
pub struct ScramSecret {
    salt: Vec<u8>,
    iterations: u32,
    stored_key: [u8; 32],
    server_key: [u8; 32],
}

impl ScramSecret {
    pub fn new(password: &str) -> ScramSecret {
        Self::with_salt(password, &random_bytes(16), 4096)
    }

    pub fn with_salt(password: &str, salt: &[u8], iterations: u32) -> ScramSecret {
        let salted = pbkdf2_sha256(password.as_bytes(), salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        ScramSecret { salt: salt.to_vec(), iterations, stored_key: sha256(&client_key), server_key: hmac_sha256(&salted, b"Server Key") }
    }
}

impl std::fmt::Debug for ScramSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScramSecret(..)")
    }
}

/// One authentication exchange.
pub struct Scram<'a> {
    secret: &'a ScramSecret,
    client_first_bare: String,
    server_first: String,
    nonce: String,
}

impl<'a> Scram<'a> {
    /// Handle the client-first message; returns the server-first message.
    pub fn start(secret: &'a ScramSecret, client_first: &str) -> Option<(Scram<'a>, String)> {
        // gs2 header "n,,", then n=user,r=nonce
        let bare = client_first.strip_prefix("n,,").or_else(|| client_first.strip_prefix("y,,"))?;
        let cnonce = bare.split(',').find_map(|p| p.strip_prefix("r="))?;
        let nonce = format!("{cnonce}{}", b64_encode(&random_bytes(18)));
        let server_first = format!("r={nonce},s={},i={}", b64_encode(&secret.salt), secret.iterations);
        Some((Scram { secret, client_first_bare: bare.to_string(), server_first: server_first.clone(), nonce }, server_first))
    }

    /// Verify the client-final message; returns the server-final message on success.
    pub fn finish(&self, client_final: &str) -> Option<String> {
        let proof_at = client_final.rfind(",p=")?;
        let without_proof = &client_final[..proof_at];
        let proof = b64_decode(&client_final[proof_at + 3..])?;
        let nonce = without_proof.split(',').find_map(|p| p.strip_prefix("r="))?;
        if nonce != self.nonce || proof.len() != 32 {
            return None;
        }
        let auth = format!("{},{},{}", self.client_first_bare, self.server_first, without_proof);
        // ClientKey = ClientProof XOR HMAC(StoredKey, AuthMessage); the
        // proof is right when H(ClientKey) is the stored key (RFC 5802 §3).
        let sig = hmac_sha256(&self.secret.stored_key, auth.as_bytes());
        let mut client_key = [0u8; 32];
        for i in 0..32 {
            client_key[i] = proof[i] ^ sig[i];
        }
        let got = sha256(&client_key);
        let mut diff = 0u8;
        for i in 0..32 {
            diff |= got[i] ^ self.secret.stored_key[i];
        }
        if diff != 0 {
            return None;
        }
        Some(format!("v={}", b64_encode(&hmac_sha256(&self.secret.server_key, auth.as_bytes()))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
            assert_eq!(b64_decode(&b64_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn pbkdf2_known_vector() {
        // RFC 7914 section 11: PBKDF2-HMAC-SHA-256("passwd", "salt", 1)
        let k = pbkdf2_sha256(b"passwd", b"salt", 1);
        assert_eq!(crate::sha256::hex(&k)[..16].to_string(), "55ac046e56e3089f");
    }

    #[test]
    fn full_exchange() {
        let secret = ScramSecret::new("secret");
        let (sc, first) = Scram::start(&secret, "n,,n=u,r=abc").unwrap();
        // act as the client
        let salt_b64 = first.split(',').find_map(|p| p.strip_prefix("s=")).unwrap();
        let salt = b64_decode(salt_b64).unwrap();
        let nonce = first.split(',').find_map(|p| p.strip_prefix("r=")).unwrap();
        let without = format!("c=biws,r={nonce}");
        let auth = format!("n=u,r=abc,{first},{without}");
        let salted = pbkdf2_sha256(b"secret", &salt, 4096);
        let ck = hmac_sha256(&salted, b"Client Key");
        let sig = hmac_sha256(&sha256(&ck), auth.as_bytes());
        let proof: Vec<u8> = ck.iter().zip(sig).map(|(a, b)| a ^ b).collect();
        let fin = format!("{without},p={}", b64_encode(&proof));
        assert!(sc.finish(&fin).unwrap().starts_with("v="));
        let bad = format!("{without},p={}", b64_encode(&[0u8; 32]));
        assert!(sc.finish(&bad).is_none());
        // a proof made from another password is refused
        let other = pbkdf2_sha256(b"secreT", &salt, 4096);
        let ck = hmac_sha256(&other, b"Client Key");
        let sig = hmac_sha256(&sha256(&ck), auth.as_bytes());
        let proof: Vec<u8> = ck.iter().zip(sig).map(|(a, b)| a ^ b).collect();
        assert!(sc.finish(&format!("{without},p={}", b64_encode(&proof))).is_none());
        // the server signature matches what the client expects
        let sk = hmac_sha256(&salted, b"Server Key");
        assert_eq!(sc.finish(&fin).unwrap(), format!("v={}", b64_encode(&hmac_sha256(&sk, auth.as_bytes()))));
    }

    #[test]
    fn rfc7677_vector() {
        // RFC 7677 section 3: user "user", password "pencil"
        let salt = b64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let secret = ScramSecret::with_salt("pencil", &salt, 4096);
        let client_first = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
        let (mut sc, _) = Scram::start(&secret, client_first).unwrap();
        // replay the RFC's server nonce
        sc.nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0".into();
        sc.server_first = format!("r={},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096", sc.nonce);
        let fin = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        assert_eq!(sc.finish(fin).unwrap(), "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
    }
}
