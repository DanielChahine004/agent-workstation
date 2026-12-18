//! Web Push cryptography: message encryption (RFC 8291, aes128gcm of RFC 8188, one record) and the VAPID token (RFC 8292, ES256).
//! Python: `webpush_encrypt`, `vapid_jwt` in job.py. Built on `ring` (already in the lock through ureq's TLS).

use ring::{aead, agreement, hkdf, rand, signature};

const RECORD_SIZE: u32 = 4096;

pub fn b64u(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));   // fallback: bytes past the end of the last chunk are zero bits in base64 (RFC 4648)
        for i in 0..=c.len() {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Base64url without padding (padding is tolerated).
pub fn unb64u(s: &str) -> Result<Vec<u8>, String> {
    let (mut acc, mut bits, mut out) = (0u32, 0u32, Vec::with_capacity(s.len() * 3 / 4));
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err(format!("not base64url: byte {c:#x}")),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], n: usize) -> Result<Vec<u8>, String> {
    struct Len(usize);
    impl hkdf::KeyType for Len {
        fn len(&self) -> usize {
            self.0
        }
    }
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let info = [info];
    let okm = prk.expand(&info, Len(n)).map_err(|_| "HKDF: output too long".to_string())?;
    let mut out = vec![0u8; n];
    okm.fill(&mut out).map_err(|_| "HKDF: cannot fill".to_string())?;
    Ok(out)
}

fn keys(secret: &[u8], ua_public: &[u8], as_public: &[u8], auth: &[u8], salt: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let info = [b"WebPush: info\0".as_slice(), ua_public, as_public].concat();
    let ikm = hkdf_sha256(auth, secret, &info, 32)?;
    Ok((hkdf_sha256(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16)?, hkdf_sha256(salt, &ikm, b"Content-Encoding: nonce\0", 12)?))
}

fn gcm(cek: &[u8]) -> Result<aead::LessSafeKey, String> {
    Ok(aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, cek).map_err(|_| "AES key".to_string())?))
}

/// The request body of one message, from the ECDH secret already computed (the RFC's appendix gives one, which tests use).
pub fn encrypt_with_secret(payload: &[u8], secret: &[u8], ua_public: &[u8], as_public: &[u8], auth: &[u8], salt: &[u8; 16]) -> Result<Vec<u8>, String> {
    if payload.len() > RECORD_SIZE as usize - 17 - 1 {
        return Err("payload does not fit one record".into());
    }
    let (cek, nonce) = keys(secret, ua_public, as_public, auth, salt)?;
    let mut buf = payload.to_vec();
    buf.push(2); // the last record's padding delimiter
    let n = aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| "nonce".to_string())?;
    gcm(&cek)?.seal_in_place_append_tag(n, aead::Aad::empty(), &mut buf).map_err(|_| "AES-GCM seal failed".to_string())?;
    let mut body = salt.to_vec();
    body.extend(RECORD_SIZE.to_be_bytes());
    body.push(u8::try_from(as_public.len()).map_err(|_| "key length".to_string())?);
    body.extend(as_public);
    body.extend(buf);
    Ok(body)
}

/// Encrypt `payload` for the browser holding `ua_public` (its p256dh, 65 bytes) and `auth` (16 bytes), with a fresh key and salt.
pub fn encrypt(payload: &[u8], ua_public: &[u8], auth: &[u8]) -> Result<Vec<u8>, String> {
    let rng = rand::SystemRandom::new();
    let eph = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).map_err(|_| "cannot make a key".to_string())?;
    let as_public = eph.compute_public_key().map_err(|_| "cannot make a public key".to_string())?;
    let mut salt = [0u8; 16];
    crate::core::random::fill(&mut salt).map_err(|e| format!("no random salt: {e}"))?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public);
    let secret = agreement::agree_ephemeral(eph, &peer, |s| s.to_vec()).map_err(|_| "the browser's key is not a P-256 point".to_string())?;
    encrypt_with_secret(payload, &secret, ua_public, as_public.as_ref(), auth, &salt)
}

/// The plaintext of a body made by `encrypt` (what the browser does). The receiver's private key is consumed by the agreement.
pub fn decrypt(body: &[u8], ua_private: agreement::EphemeralPrivateKey, ua_public: &[u8], auth: &[u8]) -> Result<Vec<u8>, String> {
    if body.len() < 21 {
        return Err("body too short".into());
    }
    let (salt, rest) = body.split_at(16);
    let idlen = rest[4] as usize;
    if rest.len() < 5 + idlen + 16 {
        return Err("body too short".into());
    }
    let as_public = &rest[5..5 + idlen];
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public);
    let secret = agreement::agree_ephemeral(ua_private, &peer, |s| s.to_vec()).map_err(|_| "the sender's key is not a P-256 point".to_string())?;
    let (cek, nonce) = keys(&secret, ua_public, as_public, auth, salt)?;
    let mut ct = rest[5 + idlen..].to_vec();
    let n = aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| "nonce".to_string())?;
    let plain = gcm(&cek)?.open_in_place(n, aead::Aad::empty(), &mut ct).map_err(|_| "decryption failed".to_string())?;
    match plain.split_last() {
        Some((2, p)) => Ok(p.to_vec()),
        _ => Err("missing the last-record delimiter".into()),
    }
}

/// The VAPID key pair of this server, from the raw 32-byte private scalar and the 65-byte public point of `vapid.json`.
pub struct Vapid {
    pub public: String,
    pair: signature::EcdsaKeyPair,
}

impl Vapid {
    pub fn load(private_b64u: &str, public_b64u: &str) -> Result<Vapid, String> {
        let (d, q) = (unb64u(private_b64u)?, unb64u(public_b64u)?);
        let rng = rand::SystemRandom::new();
        let pair = signature::EcdsaKeyPair::from_private_key_and_public_key(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &d, &q, &rng)
            .map_err(|e| format!("the VAPID private and public key do not make a P-256 key pair: {e}"))?;
        Ok(Vapid { public: public_b64u.trim_end_matches('=').to_string(), pair })
    }

    /// A new key pair: (private, public) as base64url.
    pub fn generate() -> Result<(String, String), String> {
        let rng = rand::SystemRandom::new();
        let pkcs8 = signature::EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| "cannot make a key".to_string())?;
        let pair = signature::EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).map_err(|_| "cannot read the key just made".to_string())?;
        // PKCS#8 of ring: the 32-byte scalar sits after the fixed prefix of the SEC1 structure; read it by its tag (0x04, length 0x20)
        let p = pkcs8.as_ref();
        let at = p.windows(2).position(|w| w == [0x04, 0x20]).ok_or("cannot find the private scalar in the new key")?;
        let d = &p[at + 2..at + 34];
        use signature::KeyPair;
        Ok((b64u(d), b64u(pair.public_key().as_ref())))
    }

    /// RFC 8292 token: ES256, raw r||s, valid 12 h from `now`.
    pub fn jwt(&self, aud: &str, now: f64, sub: &str) -> Result<String, String> {
        let head = format!("{}.{}", b64u(br#"{"typ":"JWT","alg":"ES256"}"#), b64u(serde_json::json!({"aud": aud, "exp": (now + 12.0 * 3600.0) as i64, "sub": sub}).to_string().as_bytes()));
        let sig = self.pair.sign(&rand::SystemRandom::new(), head.as_bytes()).map_err(|_| "cannot sign the VAPID token".to_string())?;
        Ok(format!("{head}.{}", b64u(sig.as_ref())))
    }
}

/// Does `token` (a VAPID JWT) verify against the public key `public` (65-byte point), for this audience? Used by tests and by the
/// stand-in endpoint.
pub fn verify_jwt(token: &str, public: &[u8]) -> Result<serde_json::Value, String> {
    let parts: Vec<&str> = token.split('.').collect();
    let [h, c, s] = parts.as_slice() else { return Err("not three parts".into()) };
    let sig = unb64u(s)?;
    signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, public).verify(format!("{h}.{c}").as_bytes(), &sig).map_err(|_| "signature does not verify".to_string())?;
    serde_json::from_slice(&unb64u(c)?).map_err(|e| format!("claims: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8291 appendix A. The ECDH secret is the one the RFC lists, and it was recomputed in pure Python from the RFC's two keys.
    const UA_PUBLIC: &str = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AS_PUBLIC: &str = "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
    const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
    const SECRET: &str = "kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs";
    // the body is the one in ~/opt/jobs/tests/test_job.py (test_rfc8291_appendix_a), which the Python code produces from the same inputs
    const BODY: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";

    #[test]
    fn rfc8291_appendix_a_body() {
        let salt: [u8; 16] = unb64u(SALT).unwrap().try_into().unwrap();
        let body = encrypt_with_secret(b"When I grow up, I want to be a watermelon", &unb64u(SECRET).unwrap(), &unb64u(UA_PUBLIC).unwrap(), &unb64u(AS_PUBLIC).unwrap(), &unb64u(AUTH).unwrap(), &salt).unwrap();
        assert_eq!(b64u(&body), BODY);
    }

    #[test]
    fn base64url_round_trips() {
        for n in 0..9 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 250) as u8).collect();
            assert_eq!(unb64u(&b64u(&v)).unwrap(), v);
        }
        assert_eq!(b64u(&[0xfb, 0xff]), "-_8");
        assert!(unb64u("a+b").is_err());
    }

    #[test]
    fn encrypt_decrypt_round_trip_with_fresh_keys() {
        let rng = rand::SystemRandom::new();
        let ua = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_pub = ua.compute_public_key().unwrap();
        let auth = [7u8; 16];
        let body = encrypt(b"hello \xe2\x9c\x93", ua_pub.as_ref(), &auth).unwrap();
        assert_eq!(decrypt(&body, ua, ua_pub.as_ref(), &auth).unwrap(), b"hello \xe2\x9c\x93");
        let ua2 = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        assert!(decrypt(&body, ua2, ua_pub.as_ref(), &auth).is_err(), "another key must not decrypt");
        assert!(encrypt(&vec![b'x'; 4100], ua_pub.as_ref(), &auth).is_err());
    }

    #[test]
    fn vapid_token_verifies_and_carries_its_claims() {
        let (d, q) = Vapid::generate().unwrap();
        assert_eq!(unb64u(&d).unwrap().len(), 32);
        let v = Vapid::load(&d, &q).unwrap();
        let t = v.jwt("https://push.example", 1000.0, "https://me.example").unwrap();
        let claims = verify_jwt(&t, &unb64u(&q).unwrap()).unwrap();
        assert_eq!(claims, serde_json::json!({"aud": "https://push.example", "exp": 1000 + 43200, "sub": "https://me.example"}));
        let head = t.split('.').next().unwrap();
        assert_eq!(unb64u(head).unwrap(), br#"{"typ":"JWT","alg":"ES256"}"#);
        let (_, other) = Vapid::generate().unwrap();
        assert!(verify_jwt(&t, &unb64u(&other).unwrap()).is_err());
        assert!(Vapid::load(&d, &other).is_err(), "a private key with another public key is refused");
    }
}
