//! NTLMv2 client with session security (MS-NLMP), for HTTP transports such as WinRM.
//!
//! Only NTLMv2 with extended session security is spoken; LM and NTLMv1 are never produced, and a
//! CHALLENGE_MESSAGE that does not offer extended session security is refused. All parsing of
//! server data is bounds-checked and returns `Err` instead of panicking.

use std::fmt;

use hmac::{Hmac, Mac};
use md4::Md4;
use md5::{Digest, Md5};
use sha2::{Sha256, Sha384, Sha512};

type HmacMd5 = Hmac<Md5>;

const SIGNATURE: &[u8; 8] = b"NTLMSSP\0";
const NEGOTIATE_TYPE: u32 = 1;
const CHALLENGE_TYPE: u32 = 2;
const AUTHENTICATE_TYPE: u32 = 3;

pub(crate) const NEGOTIATE_UNICODE: u32 = 0x0000_0001;
pub(crate) const REQUEST_TARGET: u32 = 0x0000_0004;
pub(crate) const NEGOTIATE_SIGN: u32 = 0x0000_0010;
pub(crate) const NEGOTIATE_SEAL: u32 = 0x0000_0020;
pub(crate) const NEGOTIATE_NTLM: u32 = 0x0000_0200;
pub(crate) const NEGOTIATE_ALWAYS_SIGN: u32 = 0x0000_8000;
pub(crate) const NEGOTIATE_EXTENDED_SESSIONSECURITY: u32 = 0x0008_0000;
pub(crate) const NEGOTIATE_TARGET_INFO: u32 = 0x0080_0000;
pub(crate) const NEGOTIATE_VERSION: u32 = 0x0200_0000;
pub(crate) const NEGOTIATE_128: u32 = 0x2000_0000;
pub(crate) const NEGOTIATE_KEY_EXCH: u32 = 0x4000_0000;
pub(crate) const NEGOTIATE_56: u32 = 0x8000_0000;

/// Flags this client asks for in the NEGOTIATE_MESSAGE.
pub(crate) const CLIENT_FLAGS: u32 = NEGOTIATE_UNICODE
    | REQUEST_TARGET
    | NEGOTIATE_SIGN
    | NEGOTIATE_SEAL
    | NEGOTIATE_NTLM
    | NEGOTIATE_ALWAYS_SIGN
    | NEGOTIATE_EXTENDED_SESSIONSECURITY
    | NEGOTIATE_VERSION
    | NEGOTIATE_128
    | NEGOTIATE_KEY_EXCH
    | NEGOTIATE_56;

/// VERSION structure: Windows 10.0 build 19041, NTLMSSP_REVISION_W2K3.
const VERSION: [u8; 8] = [10, 0, 0x61, 0x4a, 0, 0, 0, 0x0f];

const AV_EOL: u16 = 0x0000;
const AV_FLAGS: u16 = 0x0006;
const AV_TIMESTAMP: u16 = 0x0007;
const AV_CHANNEL_BINDINGS: u16 = 0x000a;
/// MsvAvFlags bit: the AUTHENTICATE_MESSAGE carries a MIC.
const AV_FLAG_MIC_PRESENT: u32 = 0x0000_0002;

/// Offset of the MIC inside the AUTHENTICATE_MESSAGE (after the fixed header and VERSION).
const MIC_OFFSET: usize = 72;
const AUTHENTICATE_HEADER_LEN: usize = MIC_OFFSET + 16;

const CLIENT_SIGN_MAGIC: &[u8] = b"session key to client-to-server signing key magic constant\0";
const SERVER_SIGN_MAGIC: &[u8] = b"session key to server-to-client signing key magic constant\0";
const CLIENT_SEAL_MAGIC: &[u8] = b"session key to client-to-server sealing key magic constant\0";
const SERVER_SEAL_MAGIC: &[u8] = b"session key to server-to-client sealing key magic constant\0";

/// Seconds between 1601-01-01 (FILETIME epoch) and 1970-01-01.
const FILETIME_UNIX_OFFSET_SECS: u64 = 11_644_473_600;

/// Account credentials for NTLM.
#[derive(Clone)]
pub struct Credentials {
    /// NetBIOS or DNS domain; empty for a UPN or a local account.
    pub domain: String,
    /// User name, or the whole UPN.
    pub user: String,
    /// Plain-text password.
    pub password: String,
}

impl Credentials {
    /// "DOMAIN\\user", "user@domain" (UPN: domain stays empty, the whole UPN is the user) or "user".
    pub fn from_login(login: &str, password: String) -> Credentials {
        match login.split_once('\\') {
            Some((domain, user)) => {
                Credentials { domain: domain.to_string(), user: user.to_string(), password }
            }
            None => Credentials { domain: String::new(), user: login.to_string(), password },
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("domain", &self.domain)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Client side of one NTLM handshake.
pub struct NtlmClient {
    credentials: Credentials,
    channel_binding: Option<Vec<u8>>,
    negotiate_message: Option<Vec<u8>>,
}

impl fmt::Debug for NtlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NtlmClient")
            .field("credentials", &self.credentials)
            .field("channel_binding", &self.channel_binding.is_some())
            .finish_non_exhaustive()
    }
}

impl NtlmClient {
    /// `channel_binding`: the application data of the GSS channel bindings, e.g. b"tls-server-end-point:" + cert hash; None over plain HTTP.
    pub fn new(credentials: Credentials, channel_binding: Option<Vec<u8>>) -> NtlmClient {
        NtlmClient { credentials, channel_binding, negotiate_message: None }
    }

    /// Bind the handshake to the TLS channel once the server's certificate is known (before
    /// [`NtlmClient::authenticate`]).
    pub fn set_channel_binding(&mut self, channel_binding: Option<Vec<u8>>) {
        self.channel_binding = channel_binding;
    }

    /// The NEGOTIATE_MESSAGE (type 1) bytes.
    pub fn negotiate(&mut self) -> Vec<u8> {
        let message = negotiate_message();
        self.negotiate_message = Some(message.clone());
        message
    }

    /// The AUTHENTICATE_MESSAGE (type 3) answering a CHALLENGE_MESSAGE (type 2), with random client challenge and exported session key; returns the message and the session for wrapping.
    pub fn authenticate(&mut self, challenge: &[u8]) -> Result<(Vec<u8>, NtlmSession), String> {
        let mut random = [0u8; 24];
        getrandom::getrandom(&mut random).map_err(|e| format!("NTLM: no randomness: {e}"))?;
        let mut client_challenge = [0u8; 8];
        let mut exported_session_key = [0u8; 16];
        client_challenge.copy_from_slice(&random[..8]);
        exported_session_key.copy_from_slice(&random[8..]);
        self.authenticate_with(challenge, client_challenge, filetime_now(), exported_session_key)
    }

    /// Same, deterministic, for tests: client challenge, timestamp (FILETIME, used only when the server's target info carries no MsvAvTimestamp), and the exported session key.
    pub fn authenticate_with(
        &mut self,
        challenge: &[u8],
        client_challenge: [u8; 8],
        timestamp: u64,
        exported_session_key: [u8; 16],
    ) -> Result<(Vec<u8>, NtlmSession), String> {
        let parsed = parse_challenge(challenge)?;
        let negotiate = match &self.negotiate_message {
            Some(message) => message.clone(),
            None => self.negotiate(),
        };
        // Echo REQUEST_TARGET as Windows does; TARGET_INFO is the server's to set.
        let flags = (CLIENT_FLAGS & (parsed.flags | REQUEST_TARGET)) | (parsed.flags & NEGOTIATE_TARGET_INFO);
        let key_exch = flags & NEGOTIATE_KEY_EXCH != 0;

        let mut pairs = parse_av_pairs(&parsed.target_info)?;
        let server_timestamp = av_timestamp(&pairs);
        let timestamp = server_timestamp.unwrap_or(timestamp);
        amend_target_info(&mut pairs, server_timestamp.is_some(), self.channel_binding.as_deref());
        let target_info = encode_av_pairs(&pairs);

        let nt_hash = ntowfv2(&self.credentials.password, &self.credentials.user, &self.credentials.domain);
        let responses =
            compute_responses(&nt_hash, &parsed.server_challenge, &client_challenge, timestamp, &target_info);
        // With a server timestamp the MIC protects the exchange and LMv2 is sent as zeros.
        let lm_response = if server_timestamp.is_some() { vec![0u8; 24] } else { responses.lm_response };

        // KXKEY for NTLMv2 is the SessionBaseKey.
        let key_exchange_key = responses.session_base_key;
        let (exported, encrypted_key) = if key_exch {
            let mut encrypted = exported_session_key;
            Rc4::new(&key_exchange_key).apply(&mut encrypted);
            (exported_session_key, encrypted.to_vec())
        } else {
            (key_exchange_key, Vec::new())
        };

        let mut message = build_authenticate(&AuthenticateFields {
            flags,
            lm_response: &lm_response,
            nt_response: &responses.nt_response,
            domain: &utf16le(&self.credentials.domain),
            user: &utf16le(&self.credentials.user),
            workstation: &[],
            encrypted_session_key: &encrypted_key,
        })?;
        if server_timestamp.is_some() {
            let mic = hmac_md5(&exported, &[&negotiate, challenge, &message]);
            message[MIC_OFFSET..MIC_OFFSET + 16].copy_from_slice(&mic);
        }
        Ok((message, NtlmSession::new(&exported, key_exch, true)))
    }
}

/// Session security state after a completed handshake (MS-NLMP 3.4, extended session security).
pub struct NtlmSession {
    out_sign_key: [u8; 16],
    in_sign_key: [u8; 16],
    out_seal: Rc4,
    in_seal: Rc4,
    out_seq: u32,
    in_seq: u32,
    key_exch: bool,
}

impl fmt::Debug for NtlmSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NtlmSession")
            .field("out_seq", &self.out_seq)
            .field("in_seq", &self.in_seq)
            .finish_non_exhaustive()
    }
}

impl NtlmSession {
    /// Keys per MS-NLMP 3.4.5.2/3.4.5.3 with 128-bit sealing; `client` picks which direction is "out".
    pub(crate) fn new(exported_session_key: &[u8; 16], key_exch: bool, client: bool) -> NtlmSession {
        let client_sign = md5_concat(exported_session_key, CLIENT_SIGN_MAGIC);
        let server_sign = md5_concat(exported_session_key, SERVER_SIGN_MAGIC);
        let client_seal = md5_concat(exported_session_key, CLIENT_SEAL_MAGIC);
        let server_seal = md5_concat(exported_session_key, SERVER_SEAL_MAGIC);
        let (out_sign_key, in_sign_key, out_seal_key, in_seal_key) = if client {
            (client_sign, server_sign, client_seal, server_seal)
        } else {
            (server_sign, client_sign, server_seal, client_seal)
        };
        NtlmSession {
            out_sign_key,
            in_sign_key,
            out_seal: Rc4::new(&out_seal_key),
            in_seal: Rc4::new(&in_seal_key),
            out_seq: 0,
            in_seq: 0,
            key_exch,
        }
    }

    /// GSS_WrapEx with sealing: (sealed message, 16-byte signature). Sequence number advances.
    pub fn wrap(&mut self, message: &[u8]) -> (Vec<u8>, [u8; 16]) {
        let mut sealed = message.to_vec();
        self.out_seal.apply(&mut sealed);
        let signature =
            make_signature(&self.out_sign_key, &mut self.out_seal, self.key_exch, self.out_seq, message);
        self.out_seq = self.out_seq.wrapping_add(1);
        (sealed, signature)
    }

    /// Unseal a server message and verify its signature; Err on a bad signature.
    ///
    /// The RC4 stream advances even on failure, so the session is unusable after an `Err`.
    pub fn unwrap(&mut self, sealed: &[u8], signature: &[u8]) -> Result<Vec<u8>, String> {
        if signature.len() != 16 {
            return Err(format!("NTLM: signature is {} bytes, expected 16", signature.len()));
        }
        let mut message = sealed.to_vec();
        self.in_seal.apply(&mut message);
        let expected =
            make_signature(&self.in_sign_key, &mut self.in_seal, self.key_exch, self.in_seq, &message);
        self.in_seq = self.in_seq.wrapping_add(1);
        if !constant_time_eq(&expected, signature) {
            return Err("NTLM: message signature does not verify".to_string());
        }
        Ok(message)
    }
}

/// The server's side of a handshake, for a test WinRM server: a CHALLENGE_MESSAGE, and the
/// session an AUTHENTICATE_MESSAGE yields when it was made with `password` (`Err` when it was not).
#[cfg(test)]
pub(crate) mod server {
    use super::*;

    /// A CHALLENGE_MESSAGE with `server_challenge`, the usual flags and a target info carrying
    /// a domain name and, when given, a timestamp.
    pub fn challenge(server_challenge: [u8; 8], timestamp: Option<u64>) -> Vec<u8> {
        let mut pairs: Vec<(u16, Vec<u8>)> = vec![(0x0002, utf16le("DOMAIN"))];
        if let Some(t) = timestamp {
            pairs.push((AV_TIMESTAMP, t.to_le_bytes().to_vec()));
        }
        let target_info = encode_av_pairs(&pairs);
        let flags = CLIENT_FLAGS | NEGOTIATE_TARGET_INFO;
        let mut m = Vec::new();
        m.extend_from_slice(SIGNATURE);
        m.extend_from_slice(&CHALLENGE_TYPE.to_le_bytes());
        // TargetName: empty, at the end.
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&56u32.to_le_bytes());
        m.extend_from_slice(&flags.to_le_bytes());
        m.extend_from_slice(&server_challenge);
        m.extend_from_slice(&[0u8; 8]);
        m.extend_from_slice(&(target_info.len() as u16).to_le_bytes());
        m.extend_from_slice(&(target_info.len() as u16).to_le_bytes());
        m.extend_from_slice(&56u32.to_le_bytes());
        m.extend_from_slice(&VERSION);
        m.extend_from_slice(&target_info);
        m
    }

    /// Check an AUTHENTICATE_MESSAGE against `password` and return the server's session.
    pub fn accept(
        authenticate: &[u8],
        server_challenge: [u8; 8],
        password: &str,
    ) -> Result<(String, NtlmSession), String> {
        let field = |at: usize| security_buffer(authenticate, at).map(<[u8]>::to_vec);
        let nt_response = field(20)?;
        let domain = String::from_utf16_lossy(
            &field(28)?.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>(),
        );
        let user = String::from_utf16_lossy(
            &field(36)?.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>(),
        );
        let encrypted_key = field(52)?;
        let flags = read_u32(authenticate, 60)?;
        if nt_response.len() < 16 {
            return Err("short NT response".into());
        }
        let nt_hash = ntowfv2(password, &user, &domain);
        let (proof, blob) = nt_response.split_at(16);
        let expected = hmac_md5(&nt_hash, &[&server_challenge, blob]);
        if !constant_time_eq(&expected, proof) {
            return Err("wrong password".into());
        }
        let session_base_key = hmac_md5(&nt_hash, &[proof]);
        let key_exch = flags & NEGOTIATE_KEY_EXCH != 0;
        let exported = if key_exch {
            let mut key = [0u8; 16];
            key.copy_from_slice(encrypted_key.get(..16).ok_or("no session key")?);
            Rc4::new(&session_base_key).apply(&mut key);
            key
        } else {
            session_base_key
        };
        Ok((user, NtlmSession::new(&exported, key_exch, false)))
    }
}

/// "tls-server-end-point:" + hash of the server certificate DER per RFC 5929 (SHA-256 unless the certificate's signature algorithm uses SHA-384/SHA-512, then that hash; MD5/SHA-1 map to SHA-256).
pub fn tls_server_end_point(cert_der: &[u8]) -> Vec<u8> {
    let mut out = b"tls-server-end-point:".to_vec();
    match signature_hash(cert_der) {
        CertHash::Sha384 => out.extend_from_slice(&Sha384::digest(cert_der)),
        CertHash::Sha512 => out.extend_from_slice(&Sha512::digest(cert_der)),
        CertHash::Sha256 => out.extend_from_slice(&Sha256::digest(cert_der)),
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum CertHash {
    Sha256,
    Sha384,
    Sha512,
}

// OID bodies (without the 0x06 tag and length).
const OID_SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_SHA512_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const OID_RSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
const OID_ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_ECDSA_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const OID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];

/// Hash named by the certificate's outer signatureAlgorithm; SHA-256 when unknown or unparsable.
fn signature_hash(cert_der: &[u8]) -> CertHash {
    signature_algorithm(cert_der).map(|(oid, params)| classify_oid(oid, params)).unwrap_or(CertHash::Sha256)
}

/// (OID, parameters) of Certificate.signatureAlgorithm.
fn signature_algorithm(cert_der: &[u8]) -> Option<(&[u8], &[u8])> {
    let (tag, certificate, _) = der_tlv(cert_der)?;
    if tag != 0x30 {
        return None;
    }
    let (_, _, rest) = der_tlv(certificate)?; // tbsCertificate
    let (tag, algorithm, _) = der_tlv(rest)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, oid, params) = der_tlv(algorithm)?;
    (tag == 0x06).then_some((oid, params))
}

fn classify_oid(oid: &[u8], params: &[u8]) -> CertHash {
    if oid == OID_SHA384_RSA || oid == OID_ECDSA_SHA384 {
        CertHash::Sha384
    } else if oid == OID_SHA512_RSA || oid == OID_ECDSA_SHA512 {
        CertHash::Sha512
    } else if oid == OID_RSA_PSS {
        // RSASSA-PSS-params: the hash algorithm sits in [0]; a scan for its OID is enough.
        if contains(params, OID_SHA384) {
            CertHash::Sha384
        } else if contains(params, OID_SHA512) {
            CertHash::Sha512
        } else {
            CertHash::Sha256
        }
    } else {
        CertHash::Sha256
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// One DER TLV: (tag, contents, remainder). Single-byte tags, definite lengths up to 4 bytes.
fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let len = rest[..count].iter().fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        rest = &rest[count..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// Fields of a CHALLENGE_MESSAGE that the client uses.
#[derive(Debug)]
pub(crate) struct Challenge {
    pub(crate) flags: u32,
    pub(crate) server_challenge: [u8; 8],
    pub(crate) target_info: Vec<u8>,
}

/// Parse and vet a CHALLENGE_MESSAGE; refuses anything without NTLMv2-grade session security.
pub(crate) fn parse_challenge(message: &[u8]) -> Result<Challenge, String> {
    if message.len() < 32 {
        return Err("NTLM: challenge message too short".to_string());
    }
    if &message[..8] != SIGNATURE {
        return Err("NTLM: challenge message has a bad signature".to_string());
    }
    if read_u32(message, 8)? != CHALLENGE_TYPE {
        return Err("NTLM: expected a CHALLENGE_MESSAGE".to_string());
    }
    let flags = read_u32(message, 20)?;
    let mut server_challenge = [0u8; 8];
    server_challenge.copy_from_slice(&message[24..32]);
    for (flag, name) in [
        (NEGOTIATE_EXTENDED_SESSIONSECURITY, "extended session security"),
        (NEGOTIATE_UNICODE, "Unicode"),
        (NEGOTIATE_NTLM, "NTLM"),
        (NEGOTIATE_SIGN, "signing"),
        (NEGOTIATE_SEAL, "sealing"),
        (NEGOTIATE_128, "128-bit keys"),
    ] {
        if flags & flag == 0 {
            return Err(format!("NTLM: server did not negotiate {name}"));
        }
    }
    let target_info = if flags & NEGOTIATE_TARGET_INFO != 0 {
        if message.len() < 48 {
            return Err("NTLM: challenge message too short for target info".to_string());
        }
        security_buffer(message, 40)?.to_vec()
    } else {
        Vec::new()
    };
    Ok(Challenge { flags, server_challenge, target_info })
}

/// Bounds-checked payload of a security buffer whose descriptor starts at `at`.
fn security_buffer(message: &[u8], at: usize) -> Result<&[u8], String> {
    let len = usize::from(read_u16(message, at)?);
    let offset = usize::try_from(read_u32(message, at + 4)?).map_err(|_| "NTLM: bad offset".to_string())?;
    let end = offset.checked_add(len).ok_or_else(|| "NTLM: field overflows".to_string())?;
    message.get(offset..end).ok_or_else(|| "NTLM: field lies outside the message".to_string())
}

fn read_u16(data: &[u8], at: usize) -> Result<u16, String> {
    let bytes = data.get(at..at + 2).ok_or_else(|| "NTLM: message truncated".to_string())?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], at: usize) -> Result<u32, String> {
    let bytes = data.get(at..at + 4).ok_or_else(|| "NTLM: message truncated".to_string())?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// AV_PAIR list up to (not including) MsvAvEOL. A list that ends without EOL is accepted.
pub(crate) fn parse_av_pairs(data: &[u8]) -> Result<Vec<(u16, Vec<u8>)>, String> {
    let mut pairs = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let id = read_u16(data, at)?;
        let len = usize::from(read_u16(data, at + 2)?);
        if id == AV_EOL {
            break;
        }
        let value =
            data.get(at + 4..at + 4 + len).ok_or_else(|| "NTLM: AV pair overruns target info".to_string())?;
        pairs.push((id, value.to_vec()));
        at += 4 + len;
    }
    Ok(pairs)
}

/// Encode pairs and MsvAvEOL. Values fit u16: they come from a u16-sized buffer or are fixed size.
fn encode_av_pairs(pairs: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, value) in pairs {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
    }
    out.extend_from_slice(&[0, 0, 0, 0]);
    out
}

fn av_timestamp(pairs: &[(u16, Vec<u8>)]) -> Option<u64> {
    pairs.iter().find(|(id, value)| *id == AV_TIMESTAMP && value.len() == 8).map(|(_, value)| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(value);
        u64::from_le_bytes(bytes)
    })
}

/// MS-NLMP 3.1.5.1.2: flag the MIC when the server sent a timestamp and add the channel bindings hash.
pub(crate) fn amend_target_info(pairs: &mut Vec<(u16, Vec<u8>)>, mic: bool, channel_binding: Option<&[u8]>) {
    if mic {
        match pairs.iter_mut().find(|(id, value)| *id == AV_FLAGS && value.len() == 4) {
            Some((_, value)) => {
                let old = u32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                *value = (old | AV_FLAG_MIC_PRESENT).to_le_bytes().to_vec();
            }
            None => pairs.push((AV_FLAGS, AV_FLAG_MIC_PRESENT.to_le_bytes().to_vec())),
        }
    }
    pairs.retain(|(id, _)| *id != AV_CHANNEL_BINDINGS);
    pairs.push((AV_CHANNEL_BINDINGS, channel_bindings_hash(channel_binding).to_vec()));
}

/// MD5 of gss_channel_bindings_struct with zero addresses; 16 zero bytes when there is none.
pub(crate) fn channel_bindings_hash(application_data: Option<&[u8]>) -> [u8; 16] {
    let Some(data) = application_data else {
        return [0u8; 16];
    };
    let mut hasher = Md5::new();
    hasher.update([0u8; 16]);
    hasher.update((data.len() as u32).to_le_bytes());
    hasher.update(data);
    hasher.finalize().into()
}

/// NTOWFv2: HMAC_MD5(MD4(UNICODE(password)), UNICODE(UPPER(user) || domain)).
pub(crate) fn ntowfv2(password: &str, user: &str, domain: &str) -> [u8; 16] {
    let nt_hash: [u8; 16] = Md4::digest(utf16le(password)).into();
    let identity = utf16le(&format!("{}{}", user.to_uppercase(), domain));
    hmac_md5(&nt_hash, &[&identity])
}

/// NTLMv2 responses and the SessionBaseKey (MS-NLMP 3.3.2).
#[derive(Debug)]
pub(crate) struct Responses {
    pub(crate) lm_response: Vec<u8>,
    pub(crate) nt_response: Vec<u8>,
    pub(crate) session_base_key: [u8; 16],
}

/// `target_info` is the encoded AV_PAIR list as it goes into temp, MsvAvEOL included.
pub(crate) fn compute_responses(
    nt_hash: &[u8; 16],
    server_challenge: &[u8; 8],
    client_challenge: &[u8; 8],
    timestamp: u64,
    target_info: &[u8],
) -> Responses {
    let mut temp = vec![0x01, 0x01, 0, 0, 0, 0, 0, 0];
    temp.extend_from_slice(&timestamp.to_le_bytes());
    temp.extend_from_slice(client_challenge);
    temp.extend_from_slice(&[0, 0, 0, 0]);
    temp.extend_from_slice(target_info);
    temp.extend_from_slice(&[0, 0, 0, 0]);

    let nt_proof = hmac_md5(nt_hash, &[server_challenge, &temp]);
    let mut nt_response = nt_proof.to_vec();
    nt_response.extend_from_slice(&temp);

    let mut lm_response = hmac_md5(nt_hash, &[server_challenge, client_challenge]).to_vec();
    lm_response.extend_from_slice(client_challenge);

    Responses { lm_response, nt_response, session_base_key: hmac_md5(nt_hash, &[&nt_proof]) }
}

pub(crate) fn negotiate_message() -> Vec<u8> {
    let mut message = Vec::with_capacity(40);
    message.extend_from_slice(SIGNATURE);
    message.extend_from_slice(&NEGOTIATE_TYPE.to_le_bytes());
    message.extend_from_slice(&CLIENT_FLAGS.to_le_bytes());
    // Empty DomainNameFields and WorkstationFields, offsets pointing past the header.
    for _ in 0..2 {
        message.extend_from_slice(&[0, 0, 0, 0]);
        message.extend_from_slice(&40u32.to_le_bytes());
    }
    message.extend_from_slice(&VERSION);
    message
}

struct AuthenticateFields<'a> {
    flags: u32,
    lm_response: &'a [u8],
    nt_response: &'a [u8],
    domain: &'a [u8],
    user: &'a [u8],
    workstation: &'a [u8],
    encrypted_session_key: &'a [u8],
}

/// AUTHENTICATE_MESSAGE with VERSION and a zeroed MIC slot.
fn build_authenticate(fields: &AuthenticateFields<'_>) -> Result<Vec<u8>, String> {
    // Header order of the security buffers; payload order differs (strings first).
    let payload_order = [
        fields.domain,
        fields.user,
        fields.workstation,
        fields.lm_response,
        fields.nt_response,
        fields.encrypted_session_key,
    ];
    let mut offsets = [0u32; 6];
    let mut at = AUTHENTICATE_HEADER_LEN;
    for (slot, data) in offsets.iter_mut().zip(payload_order) {
        if data.len() > usize::from(u16::MAX) {
            return Err("NTLM: authenticate field too long".to_string());
        }
        *slot = u32::try_from(at).map_err(|_| "NTLM: authenticate message too long".to_string())?;
        at += data.len();
    }
    let header_order =
        [(3, fields.lm_response), (4, fields.nt_response), (0, fields.domain), (1, fields.user)];

    let mut message = Vec::with_capacity(at);
    message.extend_from_slice(SIGNATURE);
    message.extend_from_slice(&AUTHENTICATE_TYPE.to_le_bytes());
    let push_buffer = |message: &mut Vec<u8>, index: usize, data: &[u8]| {
        let len = (data.len() as u16).to_le_bytes();
        message.extend_from_slice(&len);
        message.extend_from_slice(&len);
        message.extend_from_slice(&offsets[index].to_le_bytes());
    };
    for (index, data) in header_order {
        push_buffer(&mut message, index, data);
    }
    push_buffer(&mut message, 2, fields.workstation);
    push_buffer(&mut message, 5, fields.encrypted_session_key);
    message.extend_from_slice(&fields.flags.to_le_bytes());
    message.extend_from_slice(&VERSION);
    message.extend_from_slice(&[0u8; 16]);
    for data in payload_order {
        message.extend_from_slice(data);
    }
    Ok(message)
}

/// NTLMSSP_MESSAGE_SIGNATURE with extended session security (MS-NLMP 3.4.4.2).
fn make_signature(sign_key: &[u8; 16], seal: &mut Rc4, key_exch: bool, seq: u32, message: &[u8]) -> [u8; 16] {
    let seq_bytes = seq.to_le_bytes();
    let mac = hmac_md5(sign_key, &[&seq_bytes, message]);
    let mut checksum = [0u8; 8];
    checksum.copy_from_slice(&mac[..8]);
    if key_exch {
        seal.apply(&mut checksum);
    }
    let mut signature = [0u8; 16];
    signature[..4].copy_from_slice(&1u32.to_le_bytes());
    signature[4..12].copy_from_slice(&checksum);
    signature[12..].copy_from_slice(&seq_bytes);
    signature
}

fn hmac_md5(key: &[u8], parts: &[&[u8]]) -> [u8; 16] {
    let mut mac = HmacMd5::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn md5_concat(key: &[u8], magic: &[u8]) -> [u8; 16] {
    let mut hasher = Md5::new();
    hasher.update(key);
    hasher.update(magic);
    hasher.finalize().into()
}

fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Current time as a FILETIME (100 ns ticks since 1601).
fn filetime_now() -> u64 {
    let since_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (since_unix.as_secs() + FILETIME_UNIX_OFFSET_SECS) * 10_000_000
        + u64::from(since_unix.subsec_nanos() / 100)
}

/// RC4 with a keystream that persists across calls.
struct Rc4 {
    state: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Rc4 {
        let mut state = [0u8; 256];
        for (index, slot) in state.iter_mut().enumerate() {
            *slot = index as u8;
        }
        let mut j = 0u8;
        for index in 0..256 {
            j = j.wrapping_add(state[index]).wrapping_add(key[index % key.len()]);
            state.swap(index, usize::from(j));
        }
        Rc4 { state, i: 0, j: 0 }
    }

    fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.state[usize::from(self.i)]);
            self.state.swap(usize::from(self.i), usize::from(self.j));
            let k = self.state
                [usize::from(self.state[usize::from(self.i)].wrapping_add(self.state[usize::from(self.j)]))];
            *byte ^= k;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MS-NLMP 4.2.4.3 CHALLENGE_MESSAGE.
    const SPEC_CHALLENGE: [u8; 0x68] = [
        0x4e, 0x54, 0x4c, 0x4d, 0x53, 0x53, 0x50, 0x00, 0x02, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x0c,
        0x00, //
        0x38, 0x00, 0x00, 0x00, 0x33, 0x82, 0x8a, 0xe2, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef, //
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x00, 0x24, 0x00, 0x44, 0x00, 0x00,
        0x00, //
        0x06, 0x00, 0x70, 0x17, 0x00, 0x00, 0x00, 0x0f, 0x53, 0x00, 0x65, 0x00, 0x72, 0x00, 0x76,
        0x00, //
        0x65, 0x00, 0x72, 0x00, 0x02, 0x00, 0x0c, 0x00, 0x44, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x61,
        0x00, //
        0x69, 0x00, 0x6e, 0x00, 0x01, 0x00, 0x0c, 0x00, 0x53, 0x00, 0x65, 0x00, 0x72, 0x00, 0x76,
        0x00, //
        0x65, 0x00, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// MS-NLMP 4.2.4.3 AUTHENTICATE_MESSAGE (no MIC slot, workstation "COMPUTER").
    const SPEC_AUTHENTICATE: [u8; 0xe8] = [
        0x4e, 0x54, 0x4c, 0x4d, 0x53, 0x53, 0x50, 0x00, 0x03, 0x00, 0x00, 0x00, 0x18, 0x00, 0x18,
        0x00, //
        0x6c, 0x00, 0x00, 0x00, 0x54, 0x00, 0x54, 0x00, 0x84, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x0c,
        0x00, //
        0x48, 0x00, 0x00, 0x00, 0x08, 0x00, 0x08, 0x00, 0x54, 0x00, 0x00, 0x00, 0x10, 0x00, 0x10,
        0x00, //
        0x5c, 0x00, 0x00, 0x00, 0x10, 0x00, 0x10, 0x00, 0xd8, 0x00, 0x00, 0x00, 0x35, 0x82, 0x88,
        0xe2, //
        0x05, 0x01, 0x28, 0x0a, 0x00, 0x00, 0x00, 0x0f, 0x44, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x61,
        0x00, //
        0x69, 0x00, 0x6e, 0x00, 0x55, 0x00, 0x73, 0x00, 0x65, 0x00, 0x72, 0x00, 0x43, 0x00, 0x4f,
        0x00, //
        0x4d, 0x00, 0x50, 0x00, 0x55, 0x00, 0x54, 0x00, 0x45, 0x00, 0x52, 0x00, 0x86, 0xc3, 0x50,
        0x97, //
        0xac, 0x9c, 0xec, 0x10, 0x25, 0x54, 0x76, 0x4a, 0x57, 0xcc, 0xcc, 0x19, 0xaa, 0xaa, 0xaa,
        0xaa, //
        0xaa, 0xaa, 0xaa, 0xaa, 0x68, 0xcd, 0x0a, 0xb8, 0x51, 0xe5, 0x1c, 0x96, 0xaa, 0xbc, 0x92,
        0x7b, //
        0xeb, 0xef, 0x6a, 0x1c, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, //
        0x00, 0x00, 0x00, 0x00, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0x00, 0x00, 0x00,
        0x00, //
        0x02, 0x00, 0x0c, 0x00, 0x44, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x61, 0x00, 0x69, 0x00, 0x6e,
        0x00, //
        0x01, 0x00, 0x0c, 0x00, 0x53, 0x00, 0x65, 0x00, 0x72, 0x00, 0x76, 0x00, 0x65, 0x00, 0x72,
        0x00, //
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc5, 0xda, 0xd2, 0x54, 0x4f, 0xc9, 0x79,
        0x90, //
        0x94, 0xce, 0x1c, 0xe9, 0x0b, 0xc9, 0xd0, 0x3e,
    ];

    const CLIENT_CHALLENGE: [u8; 8] = [0xaa; 8];
    const SERVER_CHALLENGE: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
    const RANDOM_SESSION_KEY: [u8; 16] = [0x55; 16];

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn spec_credentials() -> Credentials {
        Credentials { domain: "Domain".into(), user: "User".into(), password: "Password".into() }
    }

    fn spec_target_info() -> Vec<u8> {
        SPEC_CHALLENGE[0x44..0x68].to_vec()
    }

    fn spec_responses() -> Responses {
        let nt_hash = ntowfv2("Password", "User", "Domain");
        compute_responses(&nt_hash, &SERVER_CHALLENGE, &CLIENT_CHALLENGE, 0, &spec_target_info())
    }

    /// Security buffer payload of an AUTHENTICATE_MESSAGE we built.
    fn field(message: &[u8], at: usize) -> Vec<u8> {
        security_buffer(message, at).unwrap().to_vec()
    }

    /// CHALLENGE_MESSAGE with the given flags and AV pairs.
    fn challenge_with(flags: u32, pairs: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let target_info = encode_av_pairs(pairs);
        let mut message = SIGNATURE.to_vec();
        message.extend_from_slice(&CHALLENGE_TYPE.to_le_bytes());
        message.extend_from_slice(&[0, 0, 0, 0, 56, 0, 0, 0]);
        message.extend_from_slice(&flags.to_le_bytes());
        message.extend_from_slice(&SERVER_CHALLENGE);
        message.extend_from_slice(&[0u8; 8]);
        let len = (target_info.len() as u16).to_le_bytes();
        message.extend_from_slice(&len);
        message.extend_from_slice(&len);
        message.extend_from_slice(&56u32.to_le_bytes());
        message.extend_from_slice(&VERSION);
        message.extend_from_slice(&target_info);
        message
    }

    #[test]
    fn spec_ntowfv2() {
        assert_eq!(
            ntowfv2("Password", "User", "Domain").to_vec(),
            hex("0c 86 8a 40 3b fd 7a 93 a3 00 1e f2 2e f0 2e 3f")
        );
    }

    #[test]
    fn spec_session_base_key() {
        assert_eq!(
            spec_responses().session_base_key.to_vec(),
            hex("8d e4 0c ca db c1 4a 82 f1 5c b0 ad 0d e9 5c a3")
        );
    }

    #[test]
    fn spec_lmv2_response() {
        assert_eq!(
            spec_responses().lm_response,
            hex("86 c3 50 97 ac 9c ec 10 25 54 76 4a 57 cc cc 19 aa aa aa aa aa aa aa aa")
        );
    }

    #[test]
    fn spec_ntlmv2_response() {
        let nt = spec_responses().nt_response;
        assert_eq!(nt[..16].to_vec(), hex("68 cd 0a b8 51 e5 1c 96 aa bc 92 7b eb ef 6a 1c"));
        // temp (4.2.4.1.3) follows NTProofStr; the whole response is the one in the spec message.
        assert_eq!(nt[16..].to_vec(), SPEC_AUTHENTICATE[0x94..0xd8].to_vec());
        assert_eq!(nt, SPEC_AUTHENTICATE[0x84..0xd8].to_vec());
    }

    #[test]
    fn spec_encrypted_session_key() {
        let mut key = RANDOM_SESSION_KEY;
        Rc4::new(&spec_responses().session_base_key).apply(&mut key);
        assert_eq!(key.to_vec(), hex("c5 da d2 54 4f c9 79 90 94 ce 1c e9 0b c9 d0 3e"));
    }

    #[test]
    fn spec_session_keys() {
        assert_eq!(
            md5_concat(&RANDOM_SESSION_KEY, CLIENT_SIGN_MAGIC).to_vec(),
            hex("47 88 dc 86 1b 47 82 f3 5d 43 fd 98 fe 1a 2d 39")
        );
        assert_eq!(
            md5_concat(&RANDOM_SESSION_KEY, CLIENT_SEAL_MAGIC).to_vec(),
            hex("59 f6 00 97 3c c4 96 0a 25 48 0a 7c 19 6e 4c 58")
        );
    }

    #[test]
    fn spec_wrap_plaintext() {
        let mut session = NtlmSession::new(&RANDOM_SESSION_KEY, true, true);
        let (sealed, signature) = session.wrap(&utf16le("Plaintext"));
        assert_eq!(sealed, hex("54 e5 01 65 bf 19 36 dc 99 60 20 c1 81 1b 0f 06 fb 5f"));
        assert_eq!(signature.to_vec(), hex("01 00 00 00 7f b3 8e c5 c5 5d 49 76 00 00 00 00"));
        // Unencrypted checksum from 4.2.4.4.
        let mac =
            hmac_md5(&md5_concat(&RANDOM_SESSION_KEY, CLIENT_SIGN_MAGIC), &[&[0; 4], &utf16le("Plaintext")]);
        assert_eq!(mac[..8].to_vec(), hex("70 35 28 51 f2 56 43 09"));
    }

    #[test]
    fn spec_challenge_parses() {
        let parsed = parse_challenge(&SPEC_CHALLENGE).unwrap();
        assert_eq!(parsed.flags, 0xe28a_8233);
        assert_eq!(parsed.server_challenge, SERVER_CHALLENGE);
        assert_eq!(parsed.target_info, spec_target_info());
        let pairs = parse_av_pairs(&parsed.target_info).unwrap();
        assert_eq!(pairs, vec![(2, utf16le("Domain")), (1, utf16le("Server"))]);
    }

    #[test]
    fn authenticate_from_spec_challenge() {
        let mut client = NtlmClient::new(spec_credentials(), None);
        let negotiate = client.negotiate();
        assert_eq!(&negotiate[..8], SIGNATURE);
        assert_eq!(read_u32(&negotiate, 12).unwrap(), CLIENT_FLAGS);
        assert_eq!(negotiate.len(), 40);

        let (message, mut session) =
            client.authenticate_with(&SPEC_CHALLENGE, CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY).unwrap();
        assert_eq!(&message[..8], SIGNATURE);
        assert_eq!(read_u32(&message, 8).unwrap(), AUTHENTICATE_TYPE);
        // No server timestamp: LMv2 is sent and the MIC slot stays zero.
        assert_eq!(field(&message, 12), &SPEC_AUTHENTICATE[0x6c..0x84]);
        assert_eq!(field(&message, 28), utf16le("Domain"));
        assert_eq!(field(&message, 36), utf16le("User"));
        assert_eq!(field(&message, 44), Vec::<u8>::new());
        assert_eq!(read_u32(&message, 60).unwrap(), 0xe288_8235);
        assert_eq!(&message[MIC_OFFSET..MIC_OFFSET + 16], &[0u8; 16]);

        // The NT response carries the server pairs plus 16 zero bytes of channel bindings.
        let nt = field(&message, 20);
        let mut pairs = parse_av_pairs(&nt[44..]).unwrap();
        assert_eq!(pairs.pop(), Some((AV_CHANNEL_BINDINGS, vec![0u8; 16])));
        assert_eq!(pairs, vec![(2, utf16le("Domain")), (1, utf16le("Server"))]);
        let expected = compute_responses(
            &ntowfv2("Password", "User", "Domain"),
            &SERVER_CHALLENGE,
            &CLIENT_CHALLENGE,
            0,
            &nt[44..nt.len() - 4],
        );
        assert_eq!(nt, expected.nt_response);
        // The amended target info changes the SessionBaseKey, hence the key exchange output.
        let mut encrypted = RANDOM_SESSION_KEY;
        Rc4::new(&expected.session_base_key).apply(&mut encrypted);
        assert_eq!(field(&message, 52), encrypted);

        // The exported key is the spec's RandomSessionKey, so the session wraps like 4.2.4.4.
        let (sealed, signature) = session.wrap(&utf16le("Plaintext"));
        assert_eq!(sealed, hex("54 e5 01 65 bf 19 36 dc 99 60 20 c1 81 1b 0f 06 fb 5f"));
        assert_eq!(signature.to_vec(), hex("01 00 00 00 7f b3 8e c5 c5 5d 49 76 00 00 00 00"));
    }

    #[test]
    fn authenticate_with_timestamp_sets_mic() {
        let timestamp: u64 = 0x01d9_0000_1234_5678;
        let flags = 0xe28a_8233;
        let challenge = challenge_with(
            flags,
            &[
                (2, utf16le("Domain")),
                (1, utf16le("Server")),
                (AV_TIMESTAMP, timestamp.to_le_bytes().to_vec()),
            ],
        );
        let binding = tls_server_end_point(b"not really a certificate");
        let mut client = NtlmClient::new(spec_credentials(), Some(binding.clone()));
        let negotiate = client.negotiate();
        let (message, _) =
            client.authenticate_with(&challenge, CLIENT_CHALLENGE, 7, RANDOM_SESSION_KEY).unwrap();

        assert_eq!(field(&message, 12), vec![0u8; 24]);
        let nt = field(&message, 20);
        // The server's timestamp wins over the one passed in.
        assert_eq!(&nt[24..32], &timestamp.to_le_bytes());
        let pairs = parse_av_pairs(&nt[44..]).unwrap();
        assert!(pairs.contains(&(AV_FLAGS, vec![2, 0, 0, 0])));
        let mut struct_bytes = vec![0u8; 16];
        struct_bytes.extend_from_slice(&(binding.len() as u32).to_le_bytes());
        struct_bytes.extend_from_slice(&binding);
        let cb: [u8; 16] = Md5::digest(&struct_bytes).into();
        assert!(pairs.contains(&(AV_CHANNEL_BINDINGS, cb.to_vec())));

        let mut zeroed = message.clone();
        zeroed[MIC_OFFSET..MIC_OFFSET + 16].fill(0);
        let mic = hmac_md5(&RANDOM_SESSION_KEY, &[&negotiate, &challenge, &zeroed]);
        assert_eq!(&message[MIC_OFFSET..MIC_OFFSET + 16], &mic);
    }

    #[test]
    fn existing_av_flags_are_merged() {
        let mut pairs = vec![(AV_FLAGS, vec![1, 0, 0, 0]), (AV_CHANNEL_BINDINGS, vec![9; 16])];
        amend_target_info(&mut pairs, true, None);
        assert_eq!(pairs, vec![(AV_FLAGS, vec![3, 0, 0, 0]), (AV_CHANNEL_BINDINGS, vec![0; 16])]);
    }

    #[test]
    fn random_authenticate_works() {
        let mut client = NtlmClient::new(spec_credentials(), None);
        client.negotiate();
        let (message, _) = client.authenticate(&SPEC_CHALLENGE).unwrap();
        assert_eq!(read_u32(&message, 8).unwrap(), AUTHENTICATE_TYPE);
        assert_ne!(field(&message, 52), &SPEC_AUTHENTICATE[0xd8..0xe8]);
    }

    #[test]
    fn from_login_parsing() {
        let c = Credentials::from_login("CORP\\alice", "pw".into());
        assert_eq!((c.domain.as_str(), c.user.as_str()), ("CORP", "alice"));
        let c = Credentials::from_login("alice@corp.example", "pw".into());
        assert_eq!((c.domain.as_str(), c.user.as_str()), ("", "alice@corp.example"));
        let c = Credentials::from_login("alice", "pw".into());
        assert_eq!((c.domain.as_str(), c.user.as_str()), ("", "alice"));
    }

    #[test]
    fn debug_hides_password() {
        let c = Credentials::from_login("CORP\\alice", "hunter2".into());
        let text = format!("{c:?}");
        assert!(!text.contains("hunter2"));
        assert!(text.contains("alice"));
        let client = NtlmClient::new(c, None);
        assert!(!format!("{client:?}").contains("hunter2"));
    }

    #[test]
    fn wrap_unwrap_round_trip_both_ways() {
        let key = [0x42u8; 16];
        let mut client = NtlmSession::new(&key, true, true);
        let mut server = NtlmSession::new(&key, true, false);
        for round in 0..3u8 {
            let request = vec![round; 100 + usize::from(round)];
            let (sealed, signature) = client.wrap(&request);
            assert_ne!(sealed, request);
            assert_eq!(server.unwrap(&sealed, &signature).unwrap(), request);
            assert_eq!(&signature[12..], &u32::from(round).to_le_bytes());

            let reply = format!("<s:Envelope>{round}</s:Envelope>").into_bytes();
            let (sealed, signature) = server.wrap(&reply);
            assert_eq!(client.unwrap(&sealed, &signature).unwrap(), reply);
        }
    }

    #[test]
    fn round_trip_without_key_exchange() {
        let key = [0x17u8; 16];
        let mut client = NtlmSession::new(&key, false, true);
        let mut server = NtlmSession::new(&key, false, false);
        let (sealed, signature) = server.wrap(b"hello");
        assert_eq!(client.unwrap(&sealed, &signature).unwrap(), b"hello");
    }

    #[test]
    fn bad_signature_rejected() {
        let key = [0x42u8; 16];
        let mut server = NtlmSession::new(&key, true, false);
        let (sealed, mut signature) = server.wrap(b"payload");
        signature[5] ^= 1;
        let mut client = NtlmSession::new(&key, true, true);
        assert!(client.unwrap(&sealed, &signature).is_err());

        let mut server = NtlmSession::new(&key, true, false);
        let (mut sealed, signature) = server.wrap(b"payload");
        sealed[0] ^= 1;
        let mut client = NtlmSession::new(&key, true, true);
        assert!(client.unwrap(&sealed, &signature).is_err());

        let mut client = NtlmSession::new(&key, true, true);
        assert!(client.unwrap(b"x", &[0u8; 15]).is_err());
    }

    #[test]
    fn replayed_message_rejected() {
        let key = [0x42u8; 16];
        let mut server = NtlmSession::new(&key, true, false);
        let mut client = NtlmSession::new(&key, true, true);
        let (sealed, signature) = server.wrap(b"one");
        client.unwrap(&sealed, &signature).unwrap();
        assert!(client.unwrap(&sealed, &signature).is_err());
    }

    #[test]
    fn hostile_challenges_rejected() {
        let mut client = NtlmClient::new(spec_credentials(), None);
        assert!(client.authenticate_with(&[], CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY).is_err());
        for cut in 0..SPEC_CHALLENGE.len() {
            let result =
                client.authenticate_with(&SPEC_CHALLENGE[..cut], CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY);
            assert!(result.is_err(), "truncated at {cut}");
        }

        let mut wrong_type = SPEC_CHALLENGE;
        wrong_type[8] = 3;
        assert!(parse_challenge(&wrong_type).is_err());

        let mut no_ess = SPEC_CHALLENGE;
        no_ess[22] &= !0x08; // clears 0x0008_0000
        assert!(parse_challenge(&no_ess).unwrap_err().contains("extended session security"));

        let mut far_offset = SPEC_CHALLENGE;
        far_offset[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_challenge(&far_offset).is_err());

        let mut long_len = SPEC_CHALLENGE;
        long_len[40..42].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse_challenge(&long_len).is_err());

        // AV pair claiming more bytes than the target info holds.
        let mut bad_pair = SPEC_CHALLENGE;
        bad_pair[0x46] = 0xff;
        assert!(client.authenticate_with(&bad_pair, CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        // xorshift: deterministic pseudo-random mutations of the spec challenge and plain noise.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut client = NtlmClient::new(spec_credentials(), None);
        for _ in 0..5000 {
            let mut message = SPEC_CHALLENGE.to_vec();
            for _ in 0..(next() % 6 + 1) {
                let at = (next() as usize) % message.len();
                message[at] = next() as u8;
            }
            let _ = client.authenticate_with(&message, CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY);
            let noise: Vec<u8> = (0..(next() % 120)).map(|_| next() as u8).collect();
            let _ = client.authenticate_with(&noise, CLIENT_CHALLENGE, 0, RANDOM_SESSION_KEY);
            let _ = tls_server_end_point(&noise);
        }
    }

    /// Minimal certificate-shaped DER: SEQUENCE { tbs, AlgorithmIdentifier, BIT STRING }.
    fn fake_cert(algorithm_oid: &[u8], params: &[u8]) -> Vec<u8> {
        let mut algorithm = vec![0x06, algorithm_oid.len() as u8];
        algorithm.extend_from_slice(algorithm_oid);
        algorithm.extend_from_slice(params);
        let mut body = vec![0x30, 0x03, 0x02, 0x01, 0x01];
        body.push(0x30);
        body.push(algorithm.len() as u8);
        body.extend_from_slice(&algorithm);
        body.extend_from_slice(&[0x03, 0x02, 0x00, 0x00]);
        let mut cert = vec![0x30, 0x81, body.len() as u8];
        cert.extend_from_slice(&body);
        cert
    }

    #[test]
    fn end_point_hash_follows_signature_algorithm() {
        let prefix = b"tls-server-end-point:".as_slice();
        let cert = fake_cert(OID_SHA384_RSA, &[0x05, 0x00]);
        assert_eq!(signature_hash(&cert), CertHash::Sha384);
        assert_eq!(tls_server_end_point(&cert), [prefix, Sha384::digest(&cert).as_slice()].concat());

        let sha256_rsa = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
        let cert = fake_cert(&sha256_rsa, &[0x05, 0x00]);
        assert_eq!(tls_server_end_point(&cert), [prefix, Sha256::digest(&cert).as_slice()].concat());

        let sha1_rsa = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05];
        assert_eq!(signature_hash(&fake_cert(&sha1_rsa, &[0x05, 0x00])), CertHash::Sha256);
        assert_eq!(signature_hash(&fake_cert(OID_ECDSA_SHA512, &[])), CertHash::Sha512);

        let mut pss_params = vec![0x30, 0x0f, 0xa0, 0x0d, 0x30, 0x0b, 0x06, 0x09];
        pss_params.extend_from_slice(OID_SHA384);
        assert_eq!(signature_hash(&fake_cert(OID_RSA_PSS, &pss_params)), CertHash::Sha384);

        assert_eq!(tls_server_end_point(b"").len(), prefix.len() + 32);
    }
}
