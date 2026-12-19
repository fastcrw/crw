//! Web Bot Auth request signing: RFC 9421 HTTP Message Signatures with
//! Ed25519, shaped by draft-ietf-webbotauth-httpsig-protocol-01.
//!
//! A signed request carries three headers:
//!
//! - `Signature-Agent`: where the public key directory lives, sent in the
//!   legacy sf-string form (`"https://..."`, draft appendix E.2.2). The draft's
//!   dictionary form is the MUST for new signers, but the deployed verifier we
//!   target documents that it implements the sf-string form and rejects the
//!   dictionary form. Switching is a change to [`Signer::sign_request_at`].
//! - `Signature-Input`: label `sig1`, components `@authority` and
//!   `signature-agent`, params `created`, `keyid` (RFC 7638 JWK thumbprint),
//!   `alg`, `expires`, `nonce`, `tag="web-bot-auth"`.
//! - `Signature`: the Ed25519 signature over the RFC 9421 signature base.
//!
//! The same key signs the directory response served at
//! [`DIRECTORY_PATH`] (draft appendix B.1).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

use crate::config::WebBotAuthConfig;

/// Well-known path of the key directory (draft section 8.1).
pub const DIRECTORY_PATH: &str = "/.well-known/http-message-signatures-directory";
/// Media type of the directory response (draft section 8.2.1).
pub const DIRECTORY_MEDIA_TYPE: &str = "application/http-message-signatures-directory+json";
/// How long a directory response signature stays valid. Draft appendix C.8
/// advises a long lifetime on directory signatures; one day matches the
/// longest request signature the config allows.
pub const DIRECTORY_SIGNATURE_SECS: u64 = 86_400;
/// The longest `expires_secs` the config accepts. The draft recommends at
/// most 24 hours after `created`.
pub const MAX_EXPIRES_SECS: u64 = 86_400;

/// Signature label on a request.
const REQUEST_LABEL: &str = "sig1";
/// Signature label on the directory response (draft appendix E.2.3).
const DIRECTORY_LABEL: &str = "binding";
const REQUEST_TAG: &str = "web-bot-auth";
const DIRECTORY_TAG: &str = "http-message-signatures-directory";

/// The header names a signed request sets. Lowercase, as HTTP/2 sends them.
pub const SIGNATURE_AGENT_HEADER: &str = "signature-agent";
pub const SIGNATURE_INPUT_HEADER: &str = "signature-input";
pub const SIGNATURE_HEADER: &str = "signature";

/// The three header values for one signed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub signature_agent: String,
    pub signature_input: String,
    pub signature: String,
}

/// A signed directory response: the body and the headers that go with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedDirectory {
    pub body: String,
    pub content_digest: String,
    pub signature_input: String,
    pub signature: String,
}

/// An Ed25519 key with the identity it signs for. Built once at startup.
pub struct Signer {
    key: Ed25519KeyPair,
    /// base64url public key (JWK `x`).
    x: String,
    /// RFC 7638 JWK SHA-256 thumbprint, base64url.
    keyid: String,
    /// The `Signature-Agent` URL exactly as configured.
    signature_agent: String,
    expires_secs: u64,
}

// Manual so key material never reaches a log line through `{:?}`.
impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer")
            .field("keyid", &self.keyid)
            .field("signature_agent", &self.signature_agent)
            .field("expires_secs", &self.expires_secs)
            .finish_non_exhaustive()
    }
}

impl Signer {
    /// `None` when no key is configured (the feature is off). A key that does
    /// not parse, a missing or non-https `signature_agent`, or an
    /// `expires_secs` outside `1..=86400` is an error, raised at startup.
    pub fn from_config(cfg: &WebBotAuthConfig) -> Result<Option<Self>, String> {
        if cfg.private_key.trim().is_empty() {
            return Ok(None);
        }
        Self::new(&cfg.private_key, &cfg.signature_agent, cfg.expires_secs).map(Some)
    }

    pub fn new(
        private_key: &str,
        signature_agent: &str,
        expires_secs: u64,
    ) -> Result<Self, String> {
        if !(1..=MAX_EXPIRES_SECS).contains(&expires_secs) {
            return Err(format!(
                "web_bot_auth.expires_secs must be between 1 and {MAX_EXPIRES_SECS}"
            ));
        }
        let signature_agent = signature_agent.trim().to_string();
        validate_signature_agent(&signature_agent)?;
        let key = parse_private_key(private_key)?;
        let x = URL_SAFE_NO_PAD.encode(key.public_key().as_ref());
        let keyid = jwk_thumbprint(&x);
        Ok(Self {
            key,
            x,
            keyid,
            signature_agent,
            expires_secs,
        })
    }

    pub fn keyid(&self) -> &str {
        &self.keyid
    }

    /// The `Signature-Agent` URL as configured.
    pub fn signature_agent(&self) -> &str {
        &self.signature_agent
    }

    /// base64url public key, the JWK `x` member.
    pub fn public_key_x(&self) -> &str {
        &self.x
    }

    /// Sign a request to `url` now, with a fresh random nonce.
    /// Fails only when the OS random source does; the caller must then not
    /// send the request at all, never send it unsigned.
    pub fn sign_request(&self, url: &url::Url) -> Result<SignedHeaders, String> {
        let mut nonce = [0u8; 64];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
            .map_err(|_| "the system random source failed; the request was not sent".to_string())?;
        Ok(self.sign_request_at(&authority(url), unix_now(), &STANDARD.encode(nonce)))
    }

    /// [`Self::sign_request`] with the inputs fixed, for known-answer tests.
    pub fn sign_request_at(&self, authority: &str, created: u64, nonce: &str) -> SignedHeaders {
        let signature_agent = format!("\"{}\"", self.signature_agent);
        let params = format!(
            ";created={created};keyid=\"{}\";alg=\"ed25519\";expires={};nonce=\"{nonce}\";tag=\"{REQUEST_TAG}\"",
            self.keyid,
            created + self.expires_secs,
        );
        let (base, signature_params) = signature_base(
            &[
                ("\"@authority\"", authority),
                ("\"signature-agent\"", &signature_agent),
            ],
            &params,
        );
        SignedHeaders {
            signature_agent,
            signature_input: format!("{REQUEST_LABEL}={signature_params}"),
            signature: format!("{REQUEST_LABEL}=:{}:", self.sign_base(&base)),
        }
    }

    /// The JWKS body the directory serves: the public key only, never `d`.
    /// Member order follows the draft's example (appendix E.2.3).
    pub fn directory_json(&self) -> String {
        format!(
            "{{\"keys\":[{{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"kid\":\"{}\",\"x\":\"{}\",\"use\":\"sig\"}}]}}",
            self.keyid, self.x
        )
    }

    /// Sign the directory response for a request that reached us as
    /// `authority`, valid from now for [`DIRECTORY_SIGNATURE_SECS`].
    pub fn sign_directory(&self, authority: &str) -> SignedDirectory {
        let now = unix_now();
        self.sign_directory_at(authority, now, now + DIRECTORY_SIGNATURE_SECS)
    }

    /// [`Self::sign_directory`] with the times fixed, for known-answer tests.
    pub fn sign_directory_at(
        &self,
        authority: &str,
        created: u64,
        expires: u64,
    ) -> SignedDirectory {
        let body = self.directory_json();
        let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
        let content_digest = format!("sha-256=:{}:", STANDARD.encode(digest.as_ref()));
        let params = format!(
            ";created={created};expires={expires};keyid=\"{}\";tag=\"{DIRECTORY_TAG}\"",
            self.keyid
        );
        let (base, signature_params) = signature_base(
            &[
                ("\"@authority\";req", authority),
                ("\"content-digest\"", &content_digest),
            ],
            &params,
        );
        SignedDirectory {
            signature_input: format!("{DIRECTORY_LABEL}={signature_params}"),
            signature: format!("{DIRECTORY_LABEL}=:{}:", self.sign_base(&base)),
            body,
            content_digest,
        }
    }

    fn sign_base(&self, base: &str) -> String {
        STANDARD.encode(self.key.sign(base.as_bytes()).as_ref())
    }
}

/// RFC 9421 section 2.5: one `<identifier>: <value>` line per covered
/// component, then the `@signature-params` line. Returns the base and the
/// signature params value (the inner list plus `params`), which is also what
/// `Signature-Input` carries after the label.
pub fn signature_base(components: &[(&str, &str)], params: &str) -> (String, String) {
    let list = components
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>()
        .join(" ");
    let signature_params = format!("({list}){params}");
    let mut base = String::new();
    for (id, value) in components {
        base.push_str(id);
        base.push_str(": ");
        base.push_str(value);
        base.push('\n');
    }
    base.push_str("\"@signature-params\": ");
    base.push_str(&signature_params);
    (base, signature_params)
}

/// RFC 9421 section 2.2.3 `@authority`: the host, lowercased (the URL parser
/// already lowercases and punycodes it, and brackets an IPv6 literal), with
/// the port only when it is not the scheme's default. It is what the client
/// sends as `Host`.
pub fn authority(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// Verify a request signature this module produced, from the three header
/// values as a server received them. Used by tests and fixtures that play the
/// verifier; not a general RFC 9421 verifier.
#[doc(hidden)]
pub fn verify_request(
    public_key_x: &str,
    authority: &str,
    signature_agent: &str,
    signature_input: &str,
    signature: &str,
) -> bool {
    let Some(signature_params) = signature_input.strip_prefix("sig1=") else {
        return false;
    };
    let base = format!(
        "\"@authority\": {authority}\n\"signature-agent\": {signature_agent}\n\"@signature-params\": {signature_params}"
    );
    let Some(sig) = signature
        .strip_prefix("sig1=:")
        .and_then(|s| s.strip_suffix(':'))
        .and_then(|s| STANDARD.decode(s).ok())
    else {
        return false;
    };
    let Ok(public) = URL_SAFE_NO_PAD.decode(public_key_x) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, public)
        .verify(base.as_bytes(), &sig)
        .is_ok()
}

/// RFC 7638 thumbprint of an Ed25519 JWK: SHA-256 over the required members
/// in lexicographic order with no whitespace, base64url.
fn jwk_thumbprint(x: &str) -> String {
    let canonical = format!("{{\"crv\":\"Ed25519\",\"kty\":\"OKP\",\"x\":\"{x}\"}}");
    URL_SAFE_NO_PAD
        .encode(ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes()).as_ref())
}

/// A PKCS#8 PEM (v1, as `openssl genpkey -algorithm ed25519` writes, or v2)
/// or a base64url 32-byte seed (a JWK `d`). The error never echoes the input.
fn parse_private_key(input: &str) -> Result<Ed25519KeyPair, String> {
    let input = input.trim();
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    if let Some(start) = input.find(BEGIN) {
        let rest = &input[start + BEGIN.len()..];
        let end = rest
            .find(END)
            .ok_or("web_bot_auth.private_key: PEM has no END line")?;
        // An env var may carry the newlines as literal `\n`.
        let b64: String = rest[..end]
            .replace("\\n", "")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let der = STANDARD
            .decode(b64)
            .map_err(|_| "web_bot_auth.private_key: PEM body is not valid base64")?;
        return Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
            .map_err(|_| "web_bot_auth.private_key: not an Ed25519 PKCS#8 key".to_string());
    }
    let seed = URL_SAFE_NO_PAD
        .decode(input.trim_end_matches('='))
        .map_err(|_| "web_bot_auth.private_key: expected a PKCS#8 PEM or a base64url seed")?;
    if seed.len() != 32 {
        return Err("web_bot_auth.private_key: an Ed25519 seed is 32 bytes".into());
    }
    Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| "web_bot_auth.private_key: not a valid Ed25519 seed".to_string())
}

/// An absolute https URL that can sit inside a structured-field string:
/// printable ASCII without `"` or `\`.
fn validate_signature_agent(value: &str) -> Result<(), String> {
    let bad = || "web_bot_auth.signature_agent must be an https URL".to_string();
    if value.is_empty() {
        return Err("web_bot_auth.signature_agent is required when private_key is set".into());
    }
    if !value
        .bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\' && b != b' ')
    {
        return Err(bad());
    }
    let url = url::Url::parse(value).map_err(|_| bad())?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(bad());
    }
    // The agent URL is sent on every request and logged at startup; a
    // credential in it would go to every site. The error does not echo it.
    if !url.username().is_empty() || url.password().is_some() {
        return Err("web_bot_auth.signature_agent must not carry a username or password".into());
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9421 appendix B.1.4 test key. Public, never used for anything real.
    const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIJ+DYvh6SEqVTm50DFtMDoQikTmiCqirVv9mWG9qfSnF\n-----END PRIVATE KEY-----\n";
    const TEST_KEY_SEED: &str = "n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU";
    const TEST_KEY_X: &str = "JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";
    const TEST_KEYID: &str = "poqkLGiymh_W0uP6PZFw-dvez3QJT5SolqXBCW38r0U";
    const AGENT: &str = "https://signature-agent.test";

    fn test_key() -> Ed25519KeyPair {
        parse_private_key(TEST_KEY_PEM).unwrap()
    }

    fn sign(base: &str) -> String {
        STANDARD.encode(test_key().sign(base.as_bytes()).as_ref())
    }

    #[test]
    fn the_test_key_parses_from_pem_and_from_its_seed() {
        let from_pem = Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap();
        let from_seed = Signer::new(TEST_KEY_SEED, AGENT, 60).unwrap();
        assert_eq!(from_pem.public_key_x(), TEST_KEY_X);
        assert_eq!(from_seed.public_key_x(), TEST_KEY_X);
        // An env var carrying the PEM newlines as literal `\n`.
        let escaped = TEST_KEY_PEM.replace('\n', "\\n");
        assert_eq!(
            Signer::new(&escaped, AGENT, 60).unwrap().keyid(),
            TEST_KEYID
        );
    }

    #[test]
    fn keyid_is_the_rfc7638_thumbprint() {
        assert_eq!(jwk_thumbprint(TEST_KEY_X), TEST_KEYID);
        assert_eq!(
            Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap().keyid(),
            TEST_KEYID
        );
    }

    /// Draft appendix E.2.2, the legacy sf-string form this module ships.
    /// The vector uses label `sig2`; the shipping label is `sig1`, so the
    /// signature is checked over the vector's own base and the shipped base is
    /// checked line by line against the same inputs.
    #[test]
    fn legacy_form_reproduces_draft_e_2_2() {
        let nonce = "e8N7S2MFd/qrd6T2R3tdfAuuANngKI7LFtKYI/vowzk4lAZYadIX6wW25MwG7DCT9RUKAJ0qVkU0mEeLElW1qg==";
        let params = format!(
            ";created=1735689600;keyid=\"{TEST_KEYID}\";alg=\"ed25519\";expires=1735693200;nonce=\"{nonce}\";tag=\"web-bot-auth\""
        );
        let (base, signature_params) = signature_base(
            &[
                ("\"@authority\"", "example.com"),
                ("\"signature-agent\"", "\"https://signature-agent.test\""),
            ],
            &params,
        );
        assert_eq!(
            base,
            format!(
                "\"@authority\": example.com\n\"signature-agent\": \"https://signature-agent.test\"\n\"@signature-params\": (\"@authority\" \"signature-agent\"){params}"
            )
        );
        assert_eq!(
            sign(&base),
            "jdq0SqOwHdyHr9+r5jw3iYZH6aNGKijYp/EstF4RQTQdi5N5YYKrD+mCT1HA1nZDsi6nJKuHxUi/5Syp3rLWBA=="
        );

        // The shipping signer, 3600 s lifetime as in the vector.
        let signer = Signer::new(TEST_KEY_PEM, AGENT, 3600).unwrap();
        let h = signer.sign_request_at("example.com", 1_735_689_600, nonce);
        assert_eq!(h.signature_agent, "\"https://signature-agent.test\"");
        assert_eq!(h.signature_input, format!("sig1={signature_params}"));
        assert_eq!(
            h.signature,
            "sig1=:jdq0SqOwHdyHr9+r5jw3iYZH6aNGKijYp/EstF4RQTQdi5N5YYKrD+mCT1HA1nZDsi6nJKuHxUi/5Syp3rLWBA==:",
            "the label is not covered, so the vector's signature is ours byte for byte"
        );
    }

    /// Draft appendix E.2.1, the dictionary form. Not shipped; pins the base
    /// builder for the day the form switches.
    #[test]
    fn dictionary_form_base_reproduces_draft_e_2_1() {
        let nonce = "n9p433xm+NJ3ph3upfBIGmsuwHw387YV7Q/F+6BSpGCVjYCqQw6rznNA8PVVLySrAWsv0hQtFioQb6E1YsauiA==";
        let params = format!(
            ";created=1735689600;keyid=\"{TEST_KEYID}\";alg=\"ed25519\";expires=4889289600;nonce=\"{nonce}\";tag=\"web-bot-auth\""
        );
        let (base, _) = signature_base(
            &[
                ("\"@authority\"", "example.com"),
                (
                    "\"signature-agent\";key=\"sig2\"",
                    "\"https://signature-agent.test\"",
                ),
            ],
            &params,
        );
        assert_eq!(
            sign(&base),
            "CGokAoY/FrPpyuzTe1Fb2kLTAH9Idw6qSFd1+D77r1firsMRCxeuLu5e6O+ek3zQgDMAzjiXtLVfqE00xnABCQ=="
        );
    }

    /// Draft appendix E.2.3: the signed directory response.
    #[test]
    fn directory_reproduces_draft_e_2_3() {
        let signer = Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap();
        let d = signer.sign_directory_at("signature-agent.test", 1_735_689_600, 4_889_289_600);
        assert_eq!(
            d.body,
            format!(
                "{{\"keys\":[{{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"kid\":\"{TEST_KEYID}\",\"x\":\"{TEST_KEY_X}\",\"use\":\"sig\"}}]}}"
            )
        );
        assert!(!d.body.contains("\"d\""), "the private key never leaves");
        assert_eq!(
            d.content_digest,
            "sha-256=:CADMT2aBdV/rqQr/NIru64ERQkCobVvllA4V0fLFDu0=:"
        );
        assert_eq!(
            d.signature_input,
            format!(
                "binding=(\"@authority\";req \"content-digest\");created=1735689600;expires=4889289600;keyid=\"{TEST_KEYID}\";tag=\"http-message-signatures-directory\""
            )
        );
        assert_eq!(
            d.signature,
            "binding=:l6P8R67tm3kujAxbHWio7ll01qrEZ0dKD/WWlGhNYEmTnFZM8Wt0VQ9zqGfvo7T/UMkBxsigzChM1Gpz7gOVBg==:"
        );
    }

    /// RFC 9421 appendix B.2.6: plain RFC components, independent of the draft.
    #[test]
    fn base_builder_reproduces_rfc9421_b_2_6() {
        let (base, signature_params) = signature_base(
            &[
                ("\"date\"", "Tue, 20 Apr 2021 02:07:55 GMT"),
                ("\"@method\"", "POST"),
                ("\"@path\"", "/foo"),
                ("\"@authority\"", "example.com"),
                ("\"content-type\"", "application/json"),
                ("\"content-length\"", "18"),
            ],
            ";created=1618884473;keyid=\"test-key-ed25519\"",
        );
        assert_eq!(
            signature_params,
            "(\"date\" \"@method\" \"@path\" \"@authority\" \"content-type\" \"content-length\");created=1618884473;keyid=\"test-key-ed25519\""
        );
        assert_eq!(
            sign(&base),
            "wqcAqbmYJ2ji2glfAMaRy4gruYYnx2nEFN2HN6jrnDnQCK1u02Gb04v9EDgwUPiu4A0w6vuQv5lIp5WPpBKRCw=="
        );
    }

    #[test]
    fn authority_follows_rfc9421_2_2_3() {
        let a = |s: &str| authority(&url::Url::parse(s).unwrap());
        assert_eq!(a("https://Example.COM/x"), "example.com");
        assert_eq!(a("https://example.com:443/"), "example.com");
        assert_eq!(a("http://example.com:80/"), "example.com");
        assert_eq!(a("http://example.com:8080/"), "example.com:8080");
        assert_eq!(a("http://[::1]:8080/"), "[::1]:8080");
        assert_eq!(a("https://bücher.example/"), "xn--bcher-kva.example");
    }

    #[test]
    fn a_fresh_signature_verifies_and_a_tampered_one_does_not() {
        let signer = Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap();
        let url = url::Url::parse("http://127.0.0.1:9000/page").unwrap();
        let h = signer.sign_request(&url).unwrap();
        assert!(h.signature_input.contains(";tag=\"web-bot-auth\""));
        assert!(verify_request(
            TEST_KEY_X,
            "127.0.0.1:9000",
            &h.signature_agent,
            &h.signature_input,
            &h.signature
        ));
        assert!(!verify_request(
            TEST_KEY_X,
            "127.0.0.1:9001",
            &h.signature_agent,
            &h.signature_input,
            &h.signature
        ));
        // Two signatures never share a nonce.
        assert_ne!(
            signer.sign_request(&url).unwrap().signature_input,
            h.signature_input
        );
    }

    #[test]
    fn expires_is_created_plus_the_configured_lifetime() {
        let signer = Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap();
        let h = signer.sign_request_at("example.com", 1000, "n");
        assert!(h.signature_input.contains(";created=1000;"));
        assert!(h.signature_input.contains(";expires=1060;"));
    }

    #[test]
    fn config_errors_are_caught_at_construction() {
        let cfg = |key: &str, agent: &str, secs: u64| WebBotAuthConfig {
            private_key: key.into(),
            signature_agent: agent.into(),
            expires_secs: secs,
        };
        assert!(
            Signer::from_config(&WebBotAuthConfig::default())
                .unwrap()
                .is_none()
        );
        assert!(
            Signer::from_config(&cfg(TEST_KEY_PEM, AGENT, 60))
                .unwrap()
                .is_some()
        );
        for bad in [
            cfg("not a key", AGENT, 60),
            cfg(TEST_KEY_PEM, "", 60),
            cfg(TEST_KEY_PEM, "http://signature-agent.test", 60),
            cfg(TEST_KEY_PEM, "https://a.test/\"x", 60),
            cfg(TEST_KEY_PEM, AGENT, 0),
            cfg(TEST_KEY_PEM, AGENT, MAX_EXPIRES_SECS + 1),
            cfg(TEST_KEY_PEM, "https://user@bot.test", 60),
            cfg(TEST_KEY_PEM, "https://user:hunter2@bot.test", 60),
            cfg(TEST_KEY_PEM, "https://:hunter2@bot.test", 60),
        ] {
            let err = Signer::from_config(&bad).unwrap_err();
            assert!(!err.contains("MC4CAQ"), "the key leaked into: {err}");
            assert!(!err.contains("hunter2"), "a credential leaked into: {err}");
        }
    }

    #[test]
    fn debug_never_prints_key_material() {
        let signer = Signer::new(TEST_KEY_PEM, AGENT, 60).unwrap();
        let cfg = WebBotAuthConfig {
            private_key: TEST_KEY_PEM.into(),
            signature_agent: AGENT.into(),
            expires_secs: 60,
        };
        for out in [format!("{signer:?}"), format!("{cfg:?}")] {
            assert!(!out.contains("MC4CAQ"), "{out}");
            assert!(!out.contains(TEST_KEY_SEED), "{out}");
        }
    }
}
