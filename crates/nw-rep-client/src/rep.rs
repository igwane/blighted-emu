// SPDX-License-Identifier: AGPL-3.0-or-later
//! The client side of one REP connection, with no sockets: DTLS, the carrier, V3 registration,
//! and ping echo (M3 spec section 3.1).
//!
//! The caller passes in received datagrams and the time and sends what [`RepClient::poll`]
//! returns. The registration request goes out as soon as the carrier is connected.

use std::io::Write;

use nw_capture::{CLIENT_TO_SERVER, LedgerWriter, SERVER_TO_CLIENT};
use nw_carrier::{
    CarrierError, Connection, ConnectionState, Event, MESSAGE_CHANNEL, ReceiveLimits,
};
use nw_common::time::unix_ms;
use nw_dtls::{DtlsClientConfig, DtlsError, DtlsSession};
use nw_reflect::{
    CLIENT_SESSION_LEN, Envelope, EnvelopeError, FramingError, LoginToken, PING_MSG_TYPE_INDEX,
    REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX, REGISTRATION_RESPONSE_MSG_TYPE_INDEX,
    RegistrationError, RegistrationRequestV3Msg, RegistrationResponseMsg, TypeId,
    decode_server_messages, encode_client_message,
};
use thiserror::Error;

/// The 16 bytes after the length of a client message: zero during registration (carrier captures
/// note section 5).
pub const ZERO_SESSION: [u8; CLIENT_SESSION_LEN] = [0; CLIENT_SESSION_LEN];

/// Failure of the client side.
#[derive(Debug, Error)]
pub enum RepError {
    /// DTLS failed.
    #[error(transparent)]
    Dtls(#[from] DtlsError),
    /// The carrier failed.
    #[error(transparent)]
    Carrier(#[from] CarrierError),
    /// A server payload did not split into envelopes.
    #[error(transparent)]
    Framing(#[from] FramingError),
    /// An envelope did not decode.
    #[error(transparent)]
    Envelope(#[from] EnvelopeError),
    /// A registration body did not decode or encode.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
}

/// Something the caller must know about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepEvent {
    /// The carrier handshake is done; the registration request is on its way.
    Connected,
    /// The registration response arrived.
    Registered(RegistrationResponseMsg),
    /// The server sent a ping; the client sent the same 8 bytes back.
    Pinged,
    /// The server closed the connection.
    Closed {
        /// Reason byte.
        reason: u8,
    },
    /// Any other server message.
    Message(Received),
}

/// A server message and the carrier channel it came on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// The carrier channel.
    pub channel: u8,
    /// The message.
    pub envelope: Envelope,
}

/// Context of every record of our own ledgers.
pub const OWN_LEDGER_CONTEXT: u64 = 1;

/// Where a client writes its plain carrier datagrams, as a capture ledger.
pub type OwnLedger = LedgerWriter<Box<dyn Write + Send>>;

/// A ledger for the first client made (`--ledger`); later clients get none.
pub struct LedgerSlot(std::sync::Mutex<Option<OwnLedger>>);

impl LedgerSlot {
    /// A slot that holds `ledger`, or nothing.
    pub fn new(ledger: Option<OwnLedger>) -> Self {
        Self(std::sync::Mutex::new(ledger))
    }

    /// `client` with the ledger when the slot still holds it.
    pub fn give(&self, client: RepClient) -> RepClient {
        let ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match ledger {
            Some(ledger) => client.with_ledger(ledger),
            None => client,
        }
    }
}

/// The whole framed client message of `type_index` with `body` (`[CRC][length][16 session
/// bytes][envelope]`, the session bytes zero), as the client sends it.
///
/// # Errors
///
/// Returns [`RepError`] when the message does not encode.
pub fn client_payload(type_index: u64, body: Vec<u8>) -> Result<Vec<u8>, RepError> {
    let envelope = Envelope::message(TypeId::FileSlot(type_index), body).encode()?;
    Ok(encode_client_message(&ZERO_SESSION, &envelope)?)
}

/// The server messages of one carrier message's `payload`.
///
/// # Errors
///
/// Returns [`RepError`] when the payload or a message does not read.
pub fn server_envelopes(payload: &[u8]) -> Result<Vec<Envelope>, RepError> {
    decode_server_messages(payload)?
        .into_iter()
        .map(|bytes| Ok(Envelope::decode(bytes)?))
        .collect()
}

/// The client side of one REP connection.
pub struct RepClient {
    dtls: DtlsSession,
    carrier: Connection,
    token: Option<LoginToken>,
    ledger: Option<OwnLedger>,
}

impl RepClient {
    /// A client that registers with `token` once DTLS and the carrier are up.
    ///
    /// # Errors
    ///
    /// Returns [`RepError::Dtls`] when the DTLS session cannot start.
    pub fn new(
        config: &DtlsClientConfig,
        mtu: u32,
        token: LoginToken,
        now_ms: u64,
    ) -> Result<Self, RepError> {
        Ok(Self {
            dtls: DtlsSession::connect(config, mtu)?,
            carrier: Connection::client(now_ms),
            token: Some(token),
            ledger: None,
        })
    }

    /// This client with every plain carrier datagram written to `ledger` (admin tools spec
    /// section 4.6): received ones after DTLS decryption, sent ones before DTLS encryption.
    #[must_use]
    pub fn with_ledger(mut self, ledger: OwnLedger) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Whether the client still writes its ledger (a write error stops it; the run goes on).
    pub fn records_ledger(&self) -> bool {
        self.ledger.is_some()
    }

    fn record(&mut self, direction: u32, datagram: &[u8]) {
        let Some(ledger) = &mut self.ledger else {
            return;
        };
        if let Err(error) = ledger.record(unix_ms(), direction, OWN_LEDGER_CONTEXT, datagram) {
            eprintln!("the ledger stops: {error}");
            self.ledger = None;
        }
    }

    /// Handles one received datagram.
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when a layer fails; the caller drops the connection.
    pub fn receive(&mut self, now_ms: u64, datagram: &[u8]) -> Result<Vec<RepEvent>, RepError> {
        let mut events = Vec::new();
        for plaintext in self.dtls.receive(datagram)? {
            self.record(SERVER_TO_CLIENT, &plaintext);
            for event in self.carrier.receive(now_ms, &plaintext)? {
                match event {
                    Event::Connected => {
                        self.register()?;
                        events.push(RepEvent::Connected);
                    }
                    Event::Message(message) => {
                        for envelope in server_envelopes(&message.payload)? {
                            events.push(self.message(message.channel, envelope)?);
                        }
                    }
                    Event::Closed { reason } => events.push(RepEvent::Closed { reason }),
                    Event::ConnectionWarning { .. } => {}
                }
            }
        }
        Ok(events)
    }

    fn register(&mut self) -> Result<(), RepError> {
        let Some(token) = self.token.take() else {
            return Ok(());
        };
        let body = RegistrationRequestV3Msg::with_login_token(token).encode()?;
        self.send(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX, body)
    }

    fn message(&mut self, channel: u8, envelope: Envelope) -> Result<RepEvent, RepError> {
        Ok(match envelope.type_index() {
            Some(REGISTRATION_RESPONSE_MSG_TYPE_INDEX) => {
                // After the registration the server sends messages over the registration limit,
                // as the gateway takes them from the client (retail captures hold messages over
                // 128 KiB; a character's login state grows with its finished quests).
                self.carrier.set_receive_limits(ReceiveLimits::SESSION);
                RepEvent::Registered(RegistrationResponseMsg::decode(&envelope.body)?)
            }
            Some(PING_MSG_TYPE_INDEX) => {
                self.send(PING_MSG_TYPE_INDEX, envelope.body)?;
                RepEvent::Pinged
            }
            _ => RepEvent::Message(Received { channel, envelope }),
        })
    }

    fn send(&mut self, type_index: u64, body: Vec<u8>) -> Result<(), RepError> {
        self.send_message(MESSAGE_CHANNEL, true, type_index, body)
    }

    /// Queues one client message of `type_index` on a carrier `channel`; the next poll sends it.
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when the carrier is not connected or the message does not encode.
    pub fn send_message(
        &mut self,
        channel: u8,
        reliable: bool,
        type_index: u64,
        body: Vec<u8>,
    ) -> Result<(), RepError> {
        self.carrier
            .send(channel, reliable, &client_payload(type_index, body)?)?;
        Ok(())
    }

    /// Queues `payload`, a whole framed client message (`[CRC][length][16 session
    /// bytes][envelope]`, `nw_reflect::framing`), on a carrier `channel` as it is: no byte of it
    /// is encoded or changed here. The next poll sends it.
    ///
    /// # Errors
    ///
    /// Returns [`RepError::Carrier`] when the carrier is not connected or refuses the message.
    pub fn send_raw(
        &mut self,
        channel: u8,
        reliable: bool,
        payload: &[u8],
    ) -> Result<(), RepError> {
        self.carrier.send(channel, reliable, payload)?;
        Ok(())
    }

    /// Closes the carrier; the next poll sends the disconnect.
    ///
    /// # Errors
    ///
    /// Returns [`RepError::Carrier`] when the disconnect cannot be queued.
    pub fn close(&mut self) -> Result<(), RepError> {
        self.carrier.close()?;
        Ok(())
    }

    /// Whether the client closed its carrier ([`RepClient::close`]).
    pub fn is_closed(&self) -> bool {
        self.carrier.state() == ConnectionState::Closed
    }

    /// Datagrams to send now: DTLS handshake flights, then carrier datagrams once DTLS is up.
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when a layer fails.
    pub fn poll(&mut self, now_ms: u64) -> Result<Vec<Vec<u8>>, RepError> {
        self.dtls.poll_timer()?;
        if self.dtls.is_established() {
            for datagram in self.carrier.poll(now_ms)? {
                self.record(CLIENT_TO_SERVER, &datagram);
                self.dtls.send(&datagram)?;
            }
        }
        Ok(self.dtls.take_transmit())
    }
}

#[cfg(test)]
mod tests {
    use nw_carrier::receiver::MAX_REGISTRATION_MESSAGE_LEN;

    use super::*;
    use crate::test_support::{
        IDENTITY, MTU, START_MS, SharedBuffer, TestServer as Server, authorized, token,
    };

    const STEP_MS: u64 = 10;
    const ROUNDS: u64 = 300;
    const PING_BODY: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 42];
    /// The byte of a message body over the registration limit.
    const LARGE_BYTE: u8 = 5;
    /// A game message the client does not read: channel 1, unreliable, as the replication.
    const OTHER_CHANNEL: u8 = 1;
    const OTHER_TYPE_INDEX: u64 = 446;
    const OTHER_BODY: [u8; 3] = [7, 8, 9];

    /// Runs both sides until `done` returns true; returns the client events and server envelopes.
    fn run(
        client: &mut RepClient,
        server: &mut Server,
        mut on_server: impl FnMut(&mut Server, &Envelope),
        done: impl Fn(&[RepEvent]) -> bool,
    ) -> (Vec<RepEvent>, Vec<Envelope>) {
        let mut events = Vec::new();
        let mut envelopes = Vec::new();
        for round in 0..ROUNDS {
            let now = START_MS + round * STEP_MS;
            for datagram in client.poll(now).expect("client poll") {
                for envelope in server.receive(now, &datagram) {
                    on_server(server, &envelope);
                    envelopes.push(envelope);
                }
            }
            for datagram in server.poll(now) {
                events.extend(client.receive(now, &datagram).expect("client receive"));
            }
            if done(&events) {
                break;
            }
        }
        (events, envelopes)
    }

    #[test]
    fn a_closed_client_says_so() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        assert!(!client.is_closed());
        client.close().expect("close");
        assert!(client.is_closed());
    }

    #[test]
    fn the_client_connects_registers_and_reads_the_response() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let response = authorized();
        let reply = response.encode().expect("response");
        let (events, envelopes) = run(
            &mut client,
            &mut server,
            |server, envelope| {
                if envelope.type_index() == Some(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX) {
                    server.send(REGISTRATION_RESPONSE_MSG_TYPE_INDEX, reply.clone());
                }
            },
            |events| {
                events
                    .iter()
                    .any(|event| matches!(event, RepEvent::Registered(_)))
            },
        );
        assert_eq!(events.first(), Some(&RepEvent::Connected));
        assert_eq!(events.last(), Some(&RepEvent::Registered(response)));
        let v3 = RegistrationRequestV3Msg::decode(&envelopes[0].body).expect("v3");
        assert_eq!(v3.login_token(), token());
    }

    #[test]
    fn after_its_registration_the_client_takes_a_message_over_the_registration_limit() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let response = authorized().encode().expect("response");
        let large = vec![LARGE_BYTE; MAX_REGISTRATION_MESSAGE_LEN + 1];
        let (events, _) = run(
            &mut client,
            &mut server,
            |server, envelope| {
                if envelope.type_index() == Some(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX) {
                    server.send(REGISTRATION_RESPONSE_MSG_TYPE_INDEX, response.clone());
                    server.send(OTHER_TYPE_INDEX, large.clone());
                }
            },
            |events| {
                events
                    .iter()
                    .any(|event| matches!(event, RepEvent::Message(_)))
            },
        );
        let expected = Received {
            channel: MESSAGE_CHANNEL,
            envelope: Envelope::message(TypeId::FileSlot(OTHER_TYPE_INDEX), large),
        };
        assert_eq!(events.last(), Some(&RepEvent::Message(expected)));
    }

    #[test]
    fn the_client_reports_other_messages_with_their_channel() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let (events, _) = run(
            &mut client,
            &mut server,
            |server, envelope| {
                if envelope.type_index() == Some(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX) {
                    server.send_on(OTHER_CHANNEL, false, OTHER_TYPE_INDEX, OTHER_BODY.to_vec());
                }
            },
            |events| {
                events
                    .iter()
                    .any(|event| matches!(event, RepEvent::Message(_)))
            },
        );
        let expected = Received {
            channel: OTHER_CHANNEL,
            envelope: Envelope::message(TypeId::FileSlot(OTHER_TYPE_INDEX), OTHER_BODY.to_vec()),
        };
        assert_eq!(events.last(), Some(&RepEvent::Message(expected)));
    }

    #[test]
    fn the_client_sends_a_message_on_any_channel() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let (events, _) = run(
            &mut client,
            &mut server,
            |_, _| {},
            |events| events.contains(&RepEvent::Connected),
        );
        assert_eq!(events.last(), Some(&RepEvent::Connected));
        client
            .send_message(OTHER_CHANNEL, false, OTHER_TYPE_INDEX, OTHER_BODY.to_vec())
            .expect("send");
        let (_, envelopes) = run(&mut client, &mut server, |_, _| {}, |_| false);
        assert!(envelopes.iter().any(|envelope| {
            envelope.type_index() == Some(OTHER_TYPE_INDEX) && envelope.body == OTHER_BODY
        }));
    }

    #[test]
    fn a_raw_message_arrives_as_it_was_given() {
        /// Session bytes that are not zero, as a recorded client message carries them.
        const SESSION: [u8; CLIENT_SESSION_LEN] = [9; CLIENT_SESSION_LEN];
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let (events, _) = run(
            &mut client,
            &mut server,
            |_, _| {},
            |events| events.contains(&RepEvent::Connected),
        );
        assert_eq!(events.last(), Some(&RepEvent::Connected));
        let envelope = Envelope::message(TypeId::FileSlot(OTHER_TYPE_INDEX), OTHER_BODY.to_vec())
            .encode()
            .expect("envelope");
        let payload = encode_client_message(&SESSION, &envelope).expect("frame");
        client
            .send_raw(OTHER_CHANNEL, false, &payload)
            .expect("send");
        let mut received = Vec::new();
        for round in 0..ROUNDS {
            let now = START_MS + round * STEP_MS;
            for datagram in client.poll(now).expect("client poll") {
                received.extend(server.receive_messages(now, &datagram));
            }
            for datagram in server.poll(now) {
                client.receive(now, &datagram).expect("client receive");
            }
        }
        let raw = received
            .iter()
            .find(|message| message.channel == OTHER_CHANNEL)
            .expect("the raw message");
        assert!(!raw.reliable);
        assert_eq!(raw.payload, payload, "byte for byte");
    }

    #[test]
    fn the_client_echoes_pings() {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS).expect("client");
        let mut server = Server::new();
        let (events, envelopes) = run(
            &mut client,
            &mut server,
            |server, envelope| {
                if envelope.type_index() == Some(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX) {
                    server.send(PING_MSG_TYPE_INDEX, PING_BODY.to_vec());
                }
            },
            |_| false,
        );
        assert!(events.contains(&RepEvent::Pinged));
        let echo = envelopes
            .iter()
            .find(|envelope| envelope.type_index() == Some(PING_MSG_TYPE_INDEX))
            .expect("echo");
        assert_eq!(echo.body, PING_BODY);
    }

    /// A writer that always fails.
    struct Broken;

    impl std::io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn registered_with(client: &mut RepClient) {
        let mut server = Server::new();
        let reply = authorized().encode().expect("response");
        let (events, _) = run(
            client,
            &mut server,
            |server, envelope| {
                if envelope.type_index() == Some(REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX) {
                    server.send(REGISTRATION_RESPONSE_MSG_TYPE_INDEX, reply.clone());
                }
            },
            |events| {
                events
                    .iter()
                    .any(|event| matches!(event, RepEvent::Registered(_)))
            },
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RepEvent::Registered(_)))
        );
    }

    fn ledger_client(out: impl std::io::Write + Send + 'static) -> RepClient {
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        RepClient::new(&config, MTU, token(), START_MS)
            .expect("client")
            .with_ledger(nw_capture::LedgerWriter::new(Box::new(out)))
    }

    #[test]
    fn a_ledger_client_records_both_directions() {
        let buffer = SharedBuffer::default();
        let mut client = ledger_client(buffer.clone());
        registered_with(&mut client);
        drop(client);
        let bytes = buffer.bytes();
        let records = nw_capture::parse_ledger(&bytes).expect("ledger");
        for direction in [nw_capture::SERVER_TO_CLIENT, nw_capture::CLIENT_TO_SERVER] {
            assert!(records.iter().any(|record| record.direction == direction));
        }
        assert!(
            records
                .iter()
                .all(|record| record.context == OWN_LEDGER_CONTEXT)
        );
    }

    #[test]
    fn the_recorded_ledger_indexes_with_the_login_messages() {
        let buffer = SharedBuffer::default();
        let mut client = ledger_client(buffer.clone());
        registered_with(&mut client);
        drop(client);
        let bytes = buffer.bytes();
        let index = nw_capture::SessionIndex::build(&bytes);
        assert!(index.failures.is_empty(), "{:?}", index.failures);
        let has = |type_index, direction| {
            index
                .types
                .iter()
                .any(|stats| stats.type_index == type_index && stats.direction == direction)
        };
        assert!(has(
            REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX,
            nw_capture::CLIENT_TO_SERVER
        ));
        assert!(has(
            REGISTRATION_RESPONSE_MSG_TYPE_INDEX,
            nw_capture::SERVER_TO_CLIENT
        ));
    }

    #[test]
    fn a_failed_write_stops_recording_not_the_run() {
        let mut client = ledger_client(Broken);
        registered_with(&mut client);
        assert!(!client.records_ledger());
    }

    #[test]
    fn a_ledger_slot_goes_to_the_first_client_only() {
        let slot = LedgerSlot::new(Some(nw_capture::LedgerWriter::new(Box::new(
            SharedBuffer::default(),
        ))));
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let first = slot.give(RepClient::new(&config, MTU, token(), START_MS).expect("client"));
        let second = slot.give(RepClient::new(&config, MTU, token(), START_MS).expect("client"));
        assert!(first.records_ledger());
        assert!(!second.records_ledger());
        let empty = LedgerSlot::new(None);
        assert!(
            !empty
                .give(RepClient::new(&config, MTU, token(), START_MS).expect("client"))
                .records_ledger()
        );
    }
}
