//! Password authentication: SCRAM-SHA-256 (RFC 5802, RFC 7677) as PostgreSQL uses it.
//!
//! The hashing, key derivation and random numbers come from `aws-lc-rs`; this module only builds
//! and reads the messages.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::{digest, hmac, pbkdf2};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use subtle::ConstantTimeEq;

use crate::error::{Result, SqlError};

/// The only SASL mechanism offered.
pub(crate) const MECHANISM: &str = "SCRAM-SHA-256";

/// PBKDF2 rounds for new passwords, as in PostgreSQL.
const DEFAULT_ITERATIONS: u32 = 4096;
const SALT_LEN: usize = 16;
const KEY_LEN: usize = 32;

/// What the server stores for a password. It is enough to check a login, but not to log in.
#[derive(Clone)]
struct Verifier {
    iterations: u32,
    salt: Vec<u8>,
    stored_key: [u8; KEY_LEN],
    server_key: [u8; KEY_LEN],
}

impl Verifier {
    fn from_password(password: &str) -> Result<Self> {
        Self::derive(
            password,
            random_bytes::<SALT_LEN>()?.to_vec(),
            DEFAULT_ITERATIONS,
        )
    }

    fn derive(password: &str, salt: Vec<u8>, iterations: u32) -> Result<Self> {
        let rounds = NonZeroU32::new(iterations)
            .ok_or_else(|| SqlError::InvalidValue("SCRAM iteration count is zero".into()))?;
        // Like PostgreSQL and its clients: a password that SASLprep refuses is used as it is.
        let password = stringprep::saslprep(password).unwrap_or(password.into());
        let mut salted = [0u8; KEY_LEN];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            rounds,
            &salt,
            password.as_bytes(),
            &mut salted,
        );
        Ok(Self {
            iterations,
            salt,
            stored_key: sha256(&hmac_sha256(&salted, b"Client Key")?)?,
            server_key: hmac_sha256(&salted, b"Server Key")?,
        })
    }

    /// Reads PostgreSQL's `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`.
    fn parse(text: &str) -> Option<Self> {
        let (params, keys) = text
            .strip_prefix(MECHANISM)?
            .strip_prefix('$')?
            .split_once('$')?;
        let (iterations, salt) = params.split_once(':')?;
        let (stored_key, server_key) = keys.split_once(':')?;
        let iterations = iterations.parse().ok().filter(|&n| n > 0)?;
        let salt = BASE64.decode(salt).ok().filter(|s| !s.is_empty())?;
        Some(Self {
            iterations,
            salt,
            stored_key: decode_key(stored_key)?,
            server_key: decode_key(server_key)?,
        })
    }
}

impl fmt::Display for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{MECHANISM}${}:{}${}:{}",
            self.iterations,
            BASE64.encode(&self.salt),
            BASE64.encode(self.stored_key),
            BASE64.encode(self.server_key)
        )
    }
}

/// The users who may connect to a [`PgServer`](crate::PgServer), with their passwords.
///
/// Every user has the same rights: this decides who gets in, not what they may do.
pub struct Users {
    verifiers: HashMap<String, Verifier>,
    /// Makes up a salt for unknown names, so that a client cannot tell which ones exist.
    unknown_user_key: hmac::Key,
}

impl fmt::Debug for Users {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Users")
            .field("names", &self.verifiers.keys())
            .finish_non_exhaustive()
    }
}

impl Users {
    /// Creates an empty list, which lets nobody in.
    pub fn new() -> Result<Self> {
        Ok(Self {
            verifiers: HashMap::new(),
            unknown_user_key: hmac::Key::new(hmac::HMAC_SHA256, &random_bytes::<KEY_LEN>()?),
        })
    }

    /// Adds a user, or changes the password of an existing one.
    pub fn with_password(mut self, name: &str, password: &str) -> Result<Self> {
        self.verifiers
            .insert(check_name(name)?.into(), Verifier::from_password(password)?);
        Ok(self)
    }

    /// Reads a file of `name:verifier` lines, as made by [`user_line`]. Empty lines and those
    /// starting with `#` are skipped.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    /// Reads the format of [`Users::load`] from a string.
    pub fn parse(text: &str) -> Result<Self> {
        let mut users = Self::new()?;
        for (idx, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // The line itself stays out of the message: it may hold a password.
            let bad =
                |what: &str| SqlError::InvalidValue(format!("users line {}: {what}", idx + 1));
            let (name, verifier) = line
                .split_once(':')
                .ok_or_else(|| bad("expected name:verifier"))?;
            let verifier = Verifier::parse(verifier)
                .ok_or_else(|| bad("the password is not a SCRAM-SHA-256 verifier"))?;
            if users
                .verifiers
                .insert(check_name(name)?.into(), verifier)
                .is_some()
            {
                return Err(bad("the user is listed twice"));
            }
        }
        Ok(users)
    }

    /// Finds the verifier of `name`, or a made-up one that no password matches.
    fn verifier(&self, name: &str) -> Result<(Verifier, bool)> {
        if let Some(verifier) = self.verifiers.get(name) {
            return Ok((verifier.clone(), true));
        }
        let mut salt = hmac::sign(&self.unknown_user_key, name.as_bytes())
            .as_ref()
            .to_vec();
        salt.truncate(SALT_LEN);
        Ok((
            Verifier {
                iterations: DEFAULT_ITERATIONS,
                salt,
                stored_key: random_bytes()?,
                server_key: random_bytes()?,
            },
            false,
        ))
    }
}

/// Makes the line that lets `name` log in with `password`, for [`Users::load`].
pub fn user_line(name: &str, password: &str) -> Result<String> {
    Ok(format!(
        "{}:{}",
        check_name(name)?,
        Verifier::from_password(password)?
    ))
}

fn check_name(name: &str) -> Result<&str> {
    if name.is_empty()
        || name.starts_with('#')
        || name.trim() != name
        || name.contains(|c: char| c == ':' || c.is_control())
    {
        return Err(SqlError::InvalidValue(format!(
            "user name {name:?} is empty, starts with '#', or has a colon, control character or outer space"
        )));
    }
    Ok(name)
}

/// Why a login failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScramError {
    /// The client broke the protocol.
    Protocol(&'static str),
    /// Wrong password or unknown user.
    Denied,
    Internal,
}

impl From<SqlError> for ScramError {
    fn from(_: SqlError) -> Self {
        Self::Internal
    }
}

/// Server side of one login, between the client's first and last message.
pub(crate) struct ScramExchange {
    verifier: Verifier,
    known_user: bool,
    /// Base64 of the header that the client's last message must repeat.
    channel_binding: String,
    nonce: String,
    /// The part of the signed text that is known so far.
    auth_message: String,
}

impl ScramExchange {
    /// Reads the client's first message and returns the reply to it.
    pub(crate) fn start(
        users: &Users,
        name: &str,
        client_first: &str,
    ) -> std::result::Result<(Self, String), ScramError> {
        let server_nonce = BASE64.encode(random_bytes::<18>()?);
        Self::start_with_nonce(users, name, client_first, &server_nonce)
    }

    fn start_with_nonce(
        users: &Users,
        name: &str,
        client_first: &str,
        server_nonce: &str,
    ) -> std::result::Result<(Self, String), ScramError> {
        // gs2-cbind-flag "," [authzid] "," [reserved-mext ","] username "," nonce ["," ext]
        let mut parts = client_first.splitn(3, ',');
        let (Some(flag), Some(authzid), Some(bare)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(ScramError::Protocol("malformed SCRAM message"));
        };
        // "y": the client could bind to the channel, but saw that this server does not offer it.
        if !matches!(flag, "n" | "y") {
            return Err(ScramError::Protocol(
                "SCRAM channel binding is not supported",
            ));
        }
        if !authzid.is_empty() {
            return Err(ScramError::Protocol(
                "SCRAM authorization identity is not supported",
            ));
        }
        let mut attrs = bare.split(',');
        // As in PostgreSQL, the name in the startup packet counts, not this one.
        if !attrs.next().is_some_and(|a| a.starts_with("n=")) {
            return Err(ScramError::Protocol("malformed SCRAM message"));
        }
        let client_nonce = attrs
            .next()
            .and_then(|a| a.strip_prefix("r="))
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or(ScramError::Protocol("malformed SCRAM nonce"))?;

        let (verifier, known_user) = users.verifier(name)?;
        let nonce = format!("{client_nonce}{server_nonce}");
        let server_first = format!(
            "r={nonce},s={},i={}",
            BASE64.encode(&verifier.salt),
            verifier.iterations
        );
        let exchange = Self {
            verifier,
            known_user,
            channel_binding: BASE64.encode(format!("{flag},,")),
            nonce,
            auth_message: format!("{bare},{server_first}"),
        };
        Ok((exchange, server_first))
    }

    /// Checks the client's proof and returns the server's own.
    pub(crate) fn finish(self, client_final: &str) -> std::result::Result<String, ScramError> {
        let malformed = ScramError::Protocol("malformed SCRAM message");
        let Some((without_proof, proof)) = client_final.rsplit_once(",p=") else {
            return Err(malformed);
        };
        let mut attrs = without_proof.split(',');
        if attrs.next().and_then(|a| a.strip_prefix("c=")) != Some(self.channel_binding.as_str()) {
            return Err(ScramError::Protocol("SCRAM channel binding check failed"));
        }
        if attrs.next().and_then(|a| a.strip_prefix("r=")) != Some(self.nonce.as_str()) {
            return Err(ScramError::Protocol("SCRAM nonce does not match"));
        }
        let Some(proof) = decode_key(proof) else {
            return Err(malformed);
        };

        let auth_message = format!("{},{without_proof}", self.auth_message);
        let signature = hmac_sha256(&self.verifier.stored_key, auth_message.as_bytes())?;
        let mut client_key = [0u8; KEY_LEN];
        for (out, (p, s)) in client_key.iter_mut().zip(proof.iter().zip(&signature)) {
            *out = p ^ s;
        }
        let matches = bool::from(sha256(&client_key)?.ct_eq(&self.verifier.stored_key));
        if !(matches && self.known_user) {
            return Err(ScramError::Denied);
        }
        let server_signature = hmac_sha256(&self.verifier.server_key, auth_message.as_bytes())?;
        Ok(format!("v={}", BASE64.encode(server_signature)))
    }
}

/// Returns bytes from the operating system's random number generator.
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| SqlError::Internal("no random numbers from the operating system".into()))?;
    Ok(bytes)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; KEY_LEN]> {
    to_key(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref())
}

fn sha256(data: &[u8]) -> Result<[u8; KEY_LEN]> {
    to_key(digest::digest(&digest::SHA256, data).as_ref())
}

fn to_key(bytes: &[u8]) -> Result<[u8; KEY_LEN]> {
    bytes
        .try_into()
        .map_err(|_| SqlError::Internal("SHA-256 output has the wrong length".into()))
}

fn decode_key(text: &str) -> Option<[u8; KEY_LEN]> {
    BASE64.decode(text).ok()?.try_into().ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const SERVER_NONCE: &str = "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
    const CLIENT_FIRST: &str = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
    const CLIENT_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";

    fn rfc_users() -> Users {
        let salt = BASE64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let verifier = Verifier::derive("pencil", salt, 4096).unwrap();
        Users::parse(&format!("# comment\n\nuser:{verifier}\n")).unwrap()
    }

    fn start(users: &Users, name: &str) -> (ScramExchange, String) {
        ScramExchange::start_with_nonce(users, name, CLIENT_FIRST, SERVER_NONCE).unwrap()
    }

    #[test]
    fn rfc_7677_example() {
        let users = rfc_users();
        let (exchange, server_first) = start(&users, "user");
        assert_eq!(
            server_first,
            format!("r=rOprNGfwEbeRWgbNEkqO{SERVER_NONCE},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096")
        );
        assert_eq!(
            exchange.finish(CLIENT_FINAL).unwrap(),
            "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
    }

    #[test]
    fn wrong_proofs_and_broken_messages_are_refused() {
        let users = rfc_users();
        let finish = |name: &str, msg: &str| start(&users, name).0.finish(msg);
        assert_eq!(finish("other", CLIENT_FINAL), Err(ScramError::Denied));
        let bad_proof = CLIENT_FINAL.replace("p=dHz", "p=dHy");
        assert_eq!(finish("user", &bad_proof), Err(ScramError::Denied));
        for msg in [
            "",
            "c=biws",
            &CLIENT_FINAL.replace("c=biws", "c=eSws"),
            &CLIENT_FINAL.replace("k0,", "k1,"),
            &CLIENT_FINAL.replace("p=dHzb", "p=dHz"),
        ] {
            assert!(matches!(finish("user", msg), Err(ScramError::Protocol(_))));
        }
        for msg in [
            "",
            "n,,",
            "n,,n=user",
            "n,,n=user,r=",
            "n,a=admin,n=user,r=abc",
            "p=tls-unique,,n=user,r=abc",
            "n,,m=ext,n=user,r=abc",
        ] {
            assert!(matches!(
                ScramExchange::start(&users, "user", msg),
                Err(ScramError::Protocol(_))
            ));
        }
        // An unknown user gets the same salt each time, as a real one would.
        assert_eq!(start(&users, "other").1, start(&users, "other").1);
        assert_ne!(start(&users, "other").1, start(&users, "another").1);
    }

    #[test]
    fn users_file_errors_do_not_show_the_line() {
        let line = user_line("anna", "secret").unwrap();
        assert!(Users::parse(&line).is_ok());
        for text in [
            "anna",
            "anna:hunter2",
            "anna:SCRAM-SHA-256$0:YWJj$a:b",
            &format!("{line}\n{line}"),
            &format!(":{line}"),
        ] {
            let err = Users::parse(text).unwrap_err().to_string();
            assert!(!err.contains("hunter2"), "{err}");
        }
        assert!(user_line("a:b", "x").is_err());
        assert!(user_line("", "x").is_err());
        assert!(!format!("{:?}", Users::parse(&line).unwrap()).contains("SCRAM"));
    }
}
