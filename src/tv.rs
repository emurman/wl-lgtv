// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! webOS client: one blocking TLS websocket connection to port 3001 (DESIGN.md §5).
//!
//! The protocol ("SSAP") is JSON over a websocket: a `register` message proves the client was
//! paired, then each `request` names an `ssap://` URI and gets a reply with the same `id`.

use std::fmt;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{HandshakeError, Message, WebSocket};

pub const WSS_PORT: u16 = 3001;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `pair` waits for someone to answer the prompt on the TV (aiowebostv uses 130 s).
const PROMPT_TIMEOUT: Duration = Duration::from_secs(130);

#[derive(Debug)]
pub enum TvError {
    /// The TV is in standby: it closes the websocket with 1008 "Try Again Later" (DESIGN.md §4).
    Asleep,
    /// No TCP connection, or a name that does not resolve.
    Unreachable(String),
    /// The TV did not answer within the time allowed for the step.
    TimedOut,
    /// No client key, or the TV wants to show a pairing prompt for the one we have.
    NotPaired,
    /// The TV refused a registration with a known key. A paired TV does this while it boots, and
    /// the next attempt succeeds (aiowebostv), so callers retry it like an unreachable TV.
    NotReady(String),
    /// Nobody accepted the pairing prompt on the TV in time.
    PromptUnanswered,
    /// The TLS handshake failed for a reason other than the pin, e.g. a bad signature.
    Tls(String),
    /// The TV's certificate is not the one recorded at pairing.
    KeyChanged { pinned: CertPin, seen: CertPin },
    /// The TV refused the registration or a request.
    Rejected {
        what: String,
        code: Option<String>,
        text: String,
    },
    /// Anything that does not follow the protocol.
    Protocol(String),
}

impl fmt::Display for TvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TvError::Asleep => write!(f, "the TV is in standby"),
            TvError::Unreachable(why) => write!(f, "the TV is unreachable: {why}"),
            TvError::TimedOut => write!(f, "the TV did not answer in time"),
            TvError::NotPaired => write!(f, "not paired with the TV: run `wl-lgtv pair`"),
            TvError::NotReady(why) => {
                write!(f, "the TV is not ready yet (registration refused: {why})")
            }
            TvError::PromptUnanswered => {
                write!(f, "nobody accepted the prompt on the TV within two minutes")
            }
            TvError::Tls(why) => write!(f, "secure connection to the TV failed: {why}"),
            TvError::KeyChanged { pinned, seen } => write!(
                f,
                "the TV's certificate changed (pinned {pinned}, now {seen}). This may not be the \
                 TV. If the TV was reset or updated, run `wl-lgtv pair`: it needs the prompt on \
                 the TV's screen, so nothing secret is sent to whatever answered"
            ),
            TvError::Rejected {
                what,
                code: Some(code),
                text,
            } => {
                write!(f, "the TV refused {what}: {code} {text}")
            }
            TvError::Rejected {
                what,
                code: None,
                text,
            } => write!(f, "the TV refused {what}: {text}"),
            TvError::Protocol(why) => write!(f, "unexpected reply from the TV: {why}"),
        }
    }
}

impl std::error::Error for TvError {}

/// SHA-256 of the TV's TLS certificate, written as 64 hex digits.
///
/// The whole certificate is pinned rather than only its public key: it is very likely shared by
/// many LG TVs (CN "LGE TV SSG", valid 2018-2034), so key pinning would add an X.509 parser for no
/// practical gain. The pin keeps an arbitrary device from posing as the TV; it cannot stop someone
/// holding LG's key (DESIGN.md §5).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CertPin(pub [u8; 32]);

impl CertPin {
    pub fn of(cert: &[u8]) -> Self {
        CertPin(Sha256::digest(cert).into())
    }
}

impl fmt::Display for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertPin({self})")
    }
}

impl FromStr for CertPin {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("`{s}` is not a SHA-256 fingerprint (64 hex digits)");
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut pin = [0u8; 32];
        for (i, byte) in pin.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| invalid())?;
        }
        Ok(CertPin(pin))
    }
}

impl serde::Serialize for CertPin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for CertPin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Which certificate to accept.
#[derive(Debug, Clone, Copy)]
pub enum Trust {
    /// Only the pinned one.
    Pinned(CertPin),
    /// Any, and report which (pairing: trust on first use).
    FirstUse,
}

/// Accepts the TV's self-signed certificate if it matches the pin, and still verifies the
/// handshake signature against it, so a copied certificate without its private key is useless.
#[derive(Debug)]
struct PinVerifier {
    trust: Trust,
    seen: Arc<Mutex<Option<CertPin>>>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let seen = CertPin::of(end_entity);
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(seen);
        match self.trust {
            Trust::Pinned(pinned) if pinned != seen => Err(rustls::Error::General(
                "TV certificate does not match the pin".into(),
            )),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

type Socket = WebSocket<StreamOwned<ClientConnection, TcpStream>>;

/// An open connection; [`register`](Connection::register) it before sending requests.
pub struct Connection {
    socket: Socket,
    cert: CertPin,
    next_id: u64,
    /// Budget for one registration or request, however much unrelated traffic arrives meanwhile.
    io_timeout: Duration,
    prompt_timeout: Duration,
    /// The end of the whole operation: no step waits past it, whatever its own budget.
    deadline: Instant,
}

/// The time left until `deadline`, or [`TvError::TimedOut`] if there is none.
fn time_left(deadline: Instant) -> Result<Duration, TvError> {
    match deadline.saturating_duration_since(Instant::now()) {
        left if left.is_zero() => Err(TvError::TimedOut),
        left => Ok(left),
    }
}

impl Connection {
    /// Connects and completes the TLS and websocket handshakes. Every step of this connection,
    /// these included, ends by `deadline`.
    pub fn open(ip: IpAddr, trust: Trust, deadline: Instant) -> Result<Self, TvError> {
        Self::open_at(SocketAddr::new(ip, WSS_PORT), trust, deadline)
    }

    pub(crate) fn open_at(
        addr: SocketAddr,
        trust: Trust,
        deadline: Instant,
    ) -> Result<Self, TvError> {
        // rustls deprecated its *ring* provider for lacking post-quantum key exchange. The TV offers
        // only classical key exchange anyway, and *ring* builds without a C/CMake toolchain.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let seen = Arc::new(Mutex::new(None));
        let verifier = PinVerifier {
            trust,
            seen: Arc::clone(&seen),
            algorithms: provider.signature_verification_algorithms,
        };
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| TvError::Tls(format!("setup: {err}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        // A resumed session would skip `verify_server_cert`, and with it the pin.
        config.resumption = Resumption::disabled();
        let tls = ClientConnection::new(Arc::new(config), ServerName::IpAddress(addr.ip().into()))
            .map_err(|err| TvError::Tls(format!("setup: {err}")))?;

        let connect = CONNECT_TIMEOUT.min(time_left(deadline)?);
        let tcp = TcpStream::connect_timeout(&addr, connect).map_err(|err| match err.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => TvError::TimedOut,
            _ => TvError::Unreachable(format!("{addr}: {err}")),
        })?;
        // Bounds the handshakes below; `recv` narrows the read timeout further for each message.
        let io = IO_TIMEOUT.min(time_left(deadline)?);
        tcp.set_read_timeout(Some(io))
            .and_then(|()| tcp.set_write_timeout(Some(io)))
            .map_err(|err| TvError::Unreachable(format!("{addr}: {err}")))?;

        let key_changed = || match (trust, *seen.lock().unwrap_or_else(|e| e.into_inner())) {
            (Trust::Pinned(pinned), Some(seen)) if pinned != seen => {
                Some(TvError::KeyChanged { pinned, seen })
            }
            _ => None,
        };
        let socket = match tungstenite::client(format!("wss://{addr}"), StreamOwned::new(tls, tcp))
        {
            Ok((socket, _response)) => socket,
            Err(HandshakeError::Failure(err)) => {
                return Err(key_changed().unwrap_or_else(|| socket_error(err)));
            }
            Err(HandshakeError::Interrupted(_)) => return Err(TvError::TimedOut),
        };
        let cert = (*seen.lock().unwrap_or_else(|e| e.into_inner()))
            .ok_or_else(|| TvError::Tls("no certificate seen".into()))?;
        Ok(Connection {
            socket,
            cert,
            next_id: 1,
            io_timeout: IO_TIMEOUT,
            prompt_timeout: PROMPT_TIMEOUT,
            deadline,
        })
    }

    /// `now + budget`, but never past the operation's deadline.
    fn step_deadline(&self, budget: Duration) -> Instant {
        (Instant::now() + budget).min(self.deadline)
    }

    /// The certificate the TV presented on this connection.
    pub fn cert(&self) -> CertPin {
        self.cert
    }

    /// Registers with `key`, or without one to start pairing. Returns the client key.
    ///
    /// With `allow_prompt` false a pairing prompt counts as [`TvError::NotPaired`] and the
    /// connection is dropped, which should withdraw the prompt: background commands must never
    /// put a dialog on the screen.
    pub fn register(&mut self, key: Option<&str>, allow_prompt: bool) -> Result<String, TvError> {
        if key.is_none() && !allow_prompt {
            return Err(TvError::NotPaired);
        }
        self.send(&registration(key))?;
        let mut deadline = self.step_deadline(self.io_timeout);
        let mut prompted = false;
        loop {
            let msg = match self.recv(deadline) {
                Err(TvError::TimedOut) if prompted => return Err(TvError::PromptUnanswered),
                other => other?,
            };
            match register_step(&msg) {
                RegisterStep::Registered(new_key) => {
                    return new_key.or(key.map(str::to_owned)).ok_or_else(|| {
                        TvError::Protocol("registered without a client key".into())
                    });
                }
                RegisterStep::Prompt if allow_prompt => {
                    prompted = true;
                    deadline = self.step_deadline(self.prompt_timeout);
                }
                RegisterStep::Prompt => return Err(TvError::NotPaired),
                RegisterStep::Unsupported(kind) => {
                    return Err(TvError::Protocol(format!(
                        "the TV asks for pairing type {kind}; only PROMPT is supported"
                    )));
                }
                RegisterStep::Error(text) if key.is_some() => return Err(TvError::NotReady(text)),
                RegisterStep::Error(text) => {
                    return Err(TvError::Rejected {
                        what: "the pairing".into(),
                        code: None,
                        text,
                    });
                }
                RegisterStep::Unrelated => {}
            }
        }
    }

    /// Sends one request and waits for its reply, returning the reply's payload.
    pub fn request(&mut self, uri: &str, payload: Value) -> Result<Value, TvError> {
        let sent = self.send_request(uri, payload)?;
        self.reply(sent, self.io_timeout)
    }

    /// Sends a request without waiting for its reply: for `turnOff`, whose reply a TV that is
    /// shutting down may never send (bscpylgtv, aiowebostv). Pass the result to
    /// [`reply`](Connection::reply) to wait for one anyway.
    pub fn send_request(&mut self, uri: &str, payload: Value) -> Result<Sent, TvError> {
        let id = format!("wl-lgtv-{}", self.next_id);
        self.next_id += 1;
        self.send(&json!({ "id": id, "type": "request", "uri": format!("ssap://{uri}"), "payload": payload }))?;
        Ok(Sent {
            id,
            uri: uri.to_owned(),
        })
    }

    /// Waits up to `wait` (and never past the deadline) for the reply to a sent request.
    pub fn reply(&mut self, sent: Sent, wait: Duration) -> Result<Value, TvError> {
        let deadline = self.step_deadline(wait);
        loop {
            let msg = self.recv(deadline)?;
            if msg.get("id").and_then(Value::as_str) == Some(sent.id.as_str()) {
                return parse_reply(&sent.uri, msg);
            }
        }
    }

    fn send(&mut self, msg: &Value) -> Result<(), TvError> {
        self.socket
            .send(Message::text(msg.to_string()))
            .map_err(socket_error)
    }

    /// The next JSON message, skipping control frames; fails once `deadline` has passed.
    fn recv(&mut self, deadline: Instant) -> Result<Value, TvError> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(TvError::TimedOut);
            }
            self.socket
                .get_mut()
                .sock
                .set_read_timeout(Some(left))
                .map_err(|err| TvError::Unreachable(err.to_string()))?;
            match self.socket.read().map_err(socket_error)? {
                Message::Text(text) => {
                    return serde_json::from_str(&text)
                        .map_err(|err| TvError::Protocol(format!("invalid JSON ({err}): {text}")));
                }
                Message::Close(Some(frame)) if frame.code == CloseCode::Policy => {
                    return Err(TvError::Asleep);
                }
                Message::Close(frame) => {
                    return Err(TvError::Unreachable(format!(
                        "the TV closed the connection: {frame:?}"
                    )));
                }
                Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
    }
}

/// A request that went out and has not been answered yet.
#[derive(Debug)]
pub struct Sent {
    id: String,
    uri: String,
}

fn socket_error(err: tungstenite::Error) -> TvError {
    match err {
        // Our own TLS stream reports rustls errors as I/O errors wrapping a `rustls::Error`.
        tungstenite::Error::Io(io)
            if io
                .get_ref()
                .is_some_and(|inner| inner.is::<rustls::Error>()) =>
        {
            TvError::Tls(io.to_string())
        }
        tungstenite::Error::Io(io)
            if matches!(io.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            TvError::TimedOut
        }
        tungstenite::Error::Io(io) => TvError::Unreachable(io.to_string()),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            TvError::Unreachable("connection closed".into())
        }
        tungstenite::Error::Tls(tls) => TvError::Tls(tls.to_string()),
        other => TvError::Protocol(other.to_string()),
    }
}

/// The registration message with an **unsigned** manifest: webOS 26 rejects the signed one that
/// every client inherited ("blacklisted certificate"); see upstream's `manifest.py` (DESIGN.md §4).
/// The TV grants exactly the permissions listed once the user accepts the prompt.
fn registration(key: Option<&str>) -> Value {
    let mut payload = json!({
        "forcePairing": false,
        "pairingType": "PROMPT",
        "manifest": {
            "appVersion": "1.1",
            "manifestVersion": 1,
            "deviceName": "wl-lgtv",
            "permissions": PERMISSIONS,
        },
    });
    if let Some(key) = key {
        payload["client-key"] = json!(key);
    }
    json!({ "type": "register", "id": "register_0", "payload": payload })
}

/// Upstream's list (from lgpowercontrol's `manifest.py`). Only `READ_POWER_STATE`,
/// `CONTROL_POWER`, `CONTROL_TV_SCREEN` and `CONTROL_INPUT_TV` are used; the rest are kept so the
/// manifest matches one that is known to pair on current firmware.
const PERMISSIONS: &[&str] = &[
    "APP_TO_APP",
    "CLOSE",
    "CONTROL_AUDIO",
    "CONTROL_DISPLAY",
    "CONTROL_INPUT_JOYSTICK",
    "CONTROL_INPUT_MEDIA_PLAYBACK",
    "CONTROL_INPUT_MEDIA_RECORDING",
    "CONTROL_INPUT_TEXT",
    "CONTROL_INPUT_TV",
    "CONTROL_MOUSE_AND_KEYBOARD",
    "CONTROL_POWER",
    "CONTROL_TV_SCREEN",
    "LAUNCH",
    "LAUNCH_WEBAPP",
    "READ_APP_STATUS",
    "READ_COUNTRY_INFO",
    "READ_CURRENT_CHANNEL",
    "READ_INPUT_DEVICE_LIST",
    "READ_INSTALLED_APPS",
    "READ_LGE_SDX",
    "READ_LGE_TV_INPUT_EVENTS",
    "READ_NETWORK_STATE",
    "READ_NOTIFICATIONS",
    "READ_POWER_STATE",
    "READ_RUNNING_APPS",
    "READ_SETTINGS",
    "READ_TV_CHANNEL_LIST",
    "READ_TV_CURRENT_TIME",
    "READ_UPDATE_INFO",
    "SEARCH",
    "TEST_OPEN",
    "TEST_PROTECTED",
    "TEST_SECURE",
    "UPDATE_FROM_REMOTE_APP",
    "WRITE_NOTIFICATION_ALERT",
    "WRITE_NOTIFICATION_TOAST",
    "WRITE_SETTINGS",
];

#[derive(Debug, PartialEq, Eq)]
enum RegisterStep {
    Registered(Option<String>),
    Prompt,
    Unsupported(String),
    Error(String),
    Unrelated,
}

fn register_step(msg: &Value) -> RegisterStep {
    if msg.get("id").and_then(Value::as_str) != Some("register_0") {
        return RegisterStep::Unrelated;
    }
    let payload = msg.get("payload");
    match msg.get("type").and_then(Value::as_str) {
        Some("registered") => RegisterStep::Registered(
            payload
                .and_then(|p| p.get("client-key"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
        Some("response") => match payload
            .and_then(|p| p.get("pairingType"))
            .and_then(Value::as_str)
        {
            Some("PROMPT") => RegisterStep::Prompt,
            Some(other) => RegisterStep::Unsupported(other.to_owned()),
            None => RegisterStep::Unrelated,
        },
        Some("error") => RegisterStep::Error(
            msg.get("error")
                .and_then(Value::as_str)
                .unwrap_or("registration failed")
                .to_owned(),
        ),
        _ => RegisterStep::Unrelated,
    }
}

/// A reply succeeds only with `returnValue: true`; errors keep the TV's `errorCode` (e.g. `-102`
/// from `turnOnScreen` on a screen that is already on), which callers branch on.
fn parse_reply(uri: &str, msg: Value) -> Result<Value, TvError> {
    let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
    let field = |key: &str| {
        payload
            .get(key)
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
    };
    let rejected = |text: String| TvError::Rejected {
        what: uri.to_owned(),
        code: field("errorCode"),
        text,
    };
    if msg.get("type").and_then(Value::as_str) == Some("error") {
        let text = msg
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_owned();
        return Err(rejected(field("errorText").unwrap_or(text)));
    }
    match payload.get("returnValue").and_then(Value::as_bool) {
        Some(true) => Ok(payload),
        Some(false) => Err(rejected(
            field("errorText").unwrap_or_else(|| "request failed".into()),
        )),
        None => Err(TvError::Protocol(format!(
            "reply without returnValue: {msg}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_unsigned_and_carries_the_key() {
        let msg = registration(Some("k1"));
        assert_eq!(msg["type"], "register");
        assert_eq!(msg["payload"]["client-key"], "k1");
        let manifest = &msg["payload"]["manifest"];
        assert!(manifest.get("signatures").is_none() && manifest.get("signed").is_none());
        let perms: Vec<_> = manifest["permissions"].as_array().unwrap().iter().collect();
        for needed in [
            "READ_POWER_STATE",
            "CONTROL_POWER",
            "CONTROL_TV_SCREEN",
            "CONTROL_INPUT_TV",
        ] {
            assert!(perms.iter().any(|p| *p == needed), "{needed}");
        }
        assert!(registration(None)["payload"].get("client-key").is_none());
    }

    #[test]
    fn register_steps() {
        let reg =
            json!({"type": "registered", "id": "register_0", "payload": {"client-key": "new"}});
        assert_eq!(
            register_step(&reg),
            RegisterStep::Registered(Some("new".into()))
        );
        let prompt =
            json!({"type": "response", "id": "register_0", "payload": {"pairingType": "PROMPT"}});
        assert_eq!(register_step(&prompt), RegisterStep::Prompt);
        let err =
            json!({"type": "error", "id": "register_0", "error": "403 cancelled", "payload": {}});
        assert_eq!(
            register_step(&err),
            RegisterStep::Error("403 cancelled".into())
        );
        let pin =
            json!({"type": "response", "id": "register_0", "payload": {"pairingType": "PIN"}});
        assert_eq!(register_step(&pin), RegisterStep::Unsupported("PIN".into()));
        let other = json!({"type": "registered", "id": "something_else", "payload": {}});
        assert_eq!(register_step(&other), RegisterStep::Unrelated);
    }

    #[test]
    fn replies() {
        let ok = json!({"type": "response", "id": "1", "payload": {"returnValue": true, "state": "Active"}});
        assert_eq!(parse_reply("x", ok).unwrap()["state"], "Active");

        let refused = json!({"type": "error", "id": "1", "error": "500 Application error",
                             "payload": {"returnValue": false, "errorCode": -102, "errorText": "already on"}});
        match parse_reply("x", refused) {
            Err(TvError::Rejected { code, text, .. }) => {
                assert_eq!(code.as_deref(), Some("-102"));
                assert_eq!(text, "already on");
            }
            other => panic!("{other:?}"),
        }
        let failed = json!({"type": "response", "id": "1", "payload": {"returnValue": false}});
        assert!(matches!(
            parse_reply("x", failed),
            Err(TvError::Rejected { .. })
        ));
        let odd = json!({"type": "response", "id": "1", "payload": {}});
        assert!(matches!(parse_reply("x", odd), Err(TvError::Protocol(_))));
    }

    #[test]
    fn cert_pin_round_trips_as_hex() {
        let pin = CertPin::of(b"certificate");
        assert_eq!(pin.to_string().parse::<CertPin>().unwrap(), pin);
        assert!("abc".parse::<CertPin>().is_err());
        assert!("zz".repeat(32).parse::<CertPin>().is_err());
    }
}

/// The client against a scripted TLS websocket server on loopback, standing in for the TV. `ops`
/// tests use it too.
#[cfg(test)]
pub(crate) mod fake_tv {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection};
    use tungstenite::protocol::CloseFrame;

    pub(crate) type Server = WebSocket<StreamOwned<ServerConnection, TcpStream>>;

    /// A deadline no test reaches.
    pub(crate) fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// Serves one client with `script`, then holds the socket until the client hangs up.
    pub(crate) fn serve(
        script: impl FnOnce(&mut Server) + Send + 'static,
    ) -> (SocketAddr, CertPin) {
        let certified = rcgen::generate_simple_self_signed(vec!["tv.test".into()]).unwrap();
        let pin = CertPin::of(certified.cert.der());
        let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                PrivateKeyDer::Pkcs8(key),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let tls = ServerConnection::new(Arc::new(config)).unwrap();
            if let Ok(mut ws) = tungstenite::accept(StreamOwned::new(tls, tcp)) {
                script(&mut ws);
                while ws.read().is_ok() {}
            }
        });
        (addr, pin)
    }

    pub(crate) fn recv(ws: &mut Server) -> Value {
        loop {
            if let Message::Text(text) = ws.read().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    pub(crate) fn send(ws: &mut Server, msg: Value) {
        ws.send(Message::text(msg.to_string())).unwrap();
    }

    pub(crate) fn accept_key(ws: &mut Server) {
        let reg = recv(ws);
        let key = reg["payload"]["client-key"].clone();
        send(
            ws,
            json!({"type": "registered", "id": "register_0", "payload": {"client-key": key}}),
        );
    }

    pub(crate) fn quick(conn: &mut Connection) {
        conn.io_timeout = Duration::from_millis(300);
        conn.prompt_timeout = Duration::from_millis(300);
    }

    #[test]
    fn pairing_waits_for_the_prompt_and_reports_the_certificate() {
        let (addr, pin) = serve(|ws| {
            let reg = recv(ws);
            assert!(reg["payload"].get("client-key").is_none());
            let prompt = json!({"type": "response", "id": "register_0", "payload": {"pairingType": "PROMPT"}});
            send(ws, prompt);
            thread::sleep(Duration::from_millis(100));
            send(
                ws,
                json!({"type": "registered", "id": "register_0", "payload": {"client-key": "new"}}),
            );
        });
        let mut conn = Connection::open_at(addr, Trust::FirstUse, later()).unwrap();
        assert_eq!(conn.cert(), pin);
        assert_eq!(conn.register(None, true).unwrap(), "new");
    }

    #[test]
    fn pinned_request_skips_unrelated_traffic() {
        let (addr, pin) = serve(|ws| {
            accept_key(ws);
            let req = recv(ws);
            send(
                ws,
                json!({"type": "response", "id": "someone-else", "payload": {"returnValue": true}}),
            );
            ws.send(Message::Ping(Default::default())).unwrap();
            let ok = req["uri"] == "ssap://com.webos.service.tvpower/power/getPowerState";
            let reply = json!({"type": "response", "id": req["id"], "payload": {"returnValue": ok, "state": "Active"}});
            send(ws, reply);
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        assert_eq!(conn.register(Some("key"), false).unwrap(), "key");
        let reply = conn.request("com.webos.service.tvpower/power/getPowerState", json!({}));
        assert_eq!(reply.unwrap()["state"], "Active");
    }

    #[test]
    fn wrong_pin_is_key_changed_before_anything_is_sent() {
        let (addr, pin) = serve(|_| panic!("the handshake must not complete"));
        let pinned = CertPin([0; 32]);
        match Connection::open_at(addr, Trust::Pinned(pinned), later()) {
            Err(TvError::KeyChanged { pinned: p, seen }) => assert_eq!((p, seen), (pinned, pin)),
            other => panic!("{:?}", other.err()),
        }
    }

    #[test]
    fn close_1008_is_asleep() {
        let (addr, pin) = serve(|ws| {
            recv(ws);
            let frame = CloseFrame {
                code: CloseCode::Policy,
                reason: "Try Again Later".into(),
            };
            let _ = ws.close(Some(frame));
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        assert!(matches!(
            conn.register(Some("key"), false),
            Err(TvError::Asleep)
        ));
    }

    #[test]
    fn registration_errors_with_a_key_are_retryable() {
        let error =
            json!({"type": "error", "id": "register_0", "error": "500 booting", "payload": {}});
        let reply = error.clone();
        let (addr, pin) = serve(move |ws| {
            recv(ws);
            send(ws, reply);
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        assert!(matches!(
            conn.register(Some("key"), false),
            Err(TvError::NotReady(_))
        ));

        let (addr, _) = serve(move |ws| {
            recv(ws);
            send(ws, error);
        });
        let mut conn = Connection::open_at(addr, Trust::FirstUse, later()).unwrap();
        assert!(matches!(
            conn.register(None, true),
            Err(TvError::Rejected { .. })
        ));
    }

    #[test]
    fn a_prompt_for_a_stale_key_is_not_paired() {
        let (addr, pin) = serve(|ws| {
            recv(ws);
            send(
                ws,
                json!({"type": "response", "id": "register_0", "payload": {"pairingType": "PROMPT"}}),
            );
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        assert!(matches!(
            conn.register(Some("stale"), false),
            Err(TvError::NotPaired)
        ));
    }

    #[test]
    fn unanswered_prompt_and_chatty_peer_hit_their_deadlines() {
        let (addr, _) = serve(|ws| {
            recv(ws);
            send(
                ws,
                json!({"type": "response", "id": "register_0", "payload": {"pairingType": "PROMPT"}}),
            );
            while ws.send(Message::text(r#"{"type":"noise"}"#)).is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let mut conn = Connection::open_at(addr, Trust::FirstUse, later()).unwrap();
        quick(&mut conn);
        let start = Instant::now();
        assert!(matches!(
            conn.register(None, true),
            Err(TvError::PromptUnanswered)
        ));
        assert!(start.elapsed() < Duration::from_secs(3));

        let (addr, pin) = serve(|ws| {
            accept_key(ws);
            recv(ws);
            while ws
                .send(Message::text(r#"{"type":"response","id":"other"}"#))
                .is_ok()
            {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        quick(&mut conn);
        conn.register(Some("key"), false).unwrap();
        let start = Instant::now();
        assert!(matches!(
            conn.request("x", json!({})),
            Err(TvError::TimedOut)
        ));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn the_operation_deadline_caps_every_step() {
        let (addr, pin) = serve(|_| {});
        assert!(matches!(
            Connection::open_at(addr, Trust::Pinned(pin), Instant::now()),
            Err(TvError::TimedOut)
        ));

        // A TV that registers and then never answers: the request ends at the operation's
        // deadline, well before its own 10 s budget.
        let (addr, pin) = serve(|ws| {
            accept_key(ws);
            recv(ws);
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), deadline).unwrap();
        conn.register(Some("key"), false).unwrap();
        assert!(matches!(
            conn.request("x", json!({})),
            Err(TvError::TimedOut)
        ));
        let late = Instant::now().saturating_duration_since(deadline);
        assert!(
            late < Duration::from_millis(500),
            "{late:?} past the deadline"
        );
    }

    #[test]
    fn a_request_can_be_sent_without_waiting() {
        let (addr, pin) = serve(|ws| {
            accept_key(ws);
            let req = recv(ws);
            assert_eq!(req["uri"], "ssap://system/turnOff");
            let frame = CloseFrame {
                code: CloseCode::Policy,
                reason: "Try Again Later".into(),
            };
            let _ = ws.close(Some(frame));
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        conn.register(Some("key"), false).unwrap();
        let sent = conn.send_request("system/turnOff", json!({})).unwrap();
        assert!(matches!(
            conn.reply(sent, Duration::from_secs(2)),
            Err(TvError::Asleep)
        ));
    }

    #[test]
    fn tls_errors_are_not_network_errors() {
        let io = std::io::Error::new(ErrorKind::InvalidData, rustls::Error::DecryptError);
        assert!(matches!(
            socket_error(tungstenite::Error::Io(io)),
            TvError::Tls(_)
        ));
    }
}
