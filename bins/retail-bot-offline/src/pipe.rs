// SPDX-License-Identifier: AGPL-3.0-or-later
//! The connection of an offline run: a client and a server carrier in this process, with no
//! DTLS and no loss, on the caller's clock. Every datagram between them goes into the bot's
//! ledger as the live client writes its own (plain carrier datagrams, both ways), so the judge
//! reads an offline run as it reads a live one.

use std::io::Write;

use nw_capture::{CLIENT_TO_SERVER, LedgerWriter, SERVER_TO_CLIENT};
use nw_carrier::{CarrierError, Connection, ConnectionState, Event, ReceiveLimits};
use nw_reflect::{FramingError, decode_client_message, encode_server_messages};
use nw_rep_client::rep::{
    OWN_LEDGER_CONTEXT, Received, RepError, client_payload, server_envelopes,
};
use retail_bot::send::Outbox;

/// Why the pipe failed.
#[derive(Debug, thiserror::Error)]
pub enum PipeError {
    /// A carrier failed.
    #[error("carrier: {0}")]
    Carrier(#[from] CarrierError),
    /// A message does not frame.
    #[error("framing: {0}")]
    Framing(#[from] FramingError),
    /// A server message does not read.
    #[error(transparent)]
    Rep(#[from] RepError),
    /// The ledger cannot be written.
    #[error("ledger: {0}")]
    Ledger(#[from] std::io::Error),
}

/// What one exchange delivered.
#[derive(Debug, Default)]
pub struct Delivered {
    /// The envelopes of the client's messages, for the server, in order.
    pub to_server: Vec<Vec<u8>>,
    /// The server's messages, for the client, in order.
    pub to_client: Vec<Received>,
    /// Whether the server closed the connection.
    pub closed: bool,
}

/// A client and a server carrier joined in this process.
pub struct Pipe<W: Write> {
    client: Connection,
    server: Connection,
    ledger: LedgerWriter<W>,
}

impl<W: Write> Pipe<W> {
    /// A pipe whose client connects on the first exchange; it writes its datagrams to `ledger`.
    pub fn new(now_ms: u64, ledger: LedgerWriter<W>) -> Self {
        Self {
            client: Connection::client(now_ms),
            server: Connection::server(now_ms),
            ledger,
        }
    }

    /// Whether both sides finished the connect handshake.
    pub fn is_connected(&self) -> bool {
        self.client.state() == ConnectionState::Connected
            && self.server.state() == ConnectionState::Connected
    }

    /// Whether the client closed the connection.
    pub fn is_closed(&self) -> bool {
        self.client.state() == ConnectionState::Closed
    }

    /// The client side, where the bot's messages go.
    pub const fn client(&mut self) -> ClientSide<'_> {
        ClientSide(&mut self.client)
    }

    /// Sends the server `envelopes` on a carrier `channel`, as the gateway does.
    ///
    /// # Errors
    ///
    /// Returns [`PipeError`] when the envelopes do not frame or the carrier refuses them.
    pub fn send_server(
        &mut self,
        channel: u8,
        reliable: bool,
        envelopes: &[Vec<u8>],
    ) -> Result<(), PipeError> {
        let envelopes: Vec<&[u8]> = envelopes.iter().map(Vec::as_slice).collect();
        let payload = encode_server_messages(&envelopes)?;
        self.server.send(channel, reliable, &payload)?;
        Ok(())
    }

    /// Carries the datagrams both sides have at `now_ms` (Unix milliseconds) to the other side,
    /// and writes each one to the ledger.
    ///
    /// # Errors
    ///
    /// Returns [`PipeError`] when a side, the framing or the ledger fails.
    pub fn exchange(&mut self, now_ms: u64) -> Result<Delivered, PipeError> {
        let mut delivered = Delivered::default();
        for datagram in self.client.poll(now_ms)? {
            self.ledger
                .record(now_ms, CLIENT_TO_SERVER, OWN_LEDGER_CONTEXT, &datagram)?;
            for event in self.server.receive(now_ms, &datagram)? {
                match event {
                    Event::Connected => self.server.set_receive_limits(ReceiveLimits::SESSION),
                    Event::Message(message) => delivered
                        .to_server
                        .push(decode_client_message(&message.payload)?.envelope.to_vec()),
                    Event::Closed { .. } | Event::ConnectionWarning { .. } => {}
                }
            }
        }
        for datagram in self.server.poll(now_ms)? {
            self.ledger
                .record(now_ms, SERVER_TO_CLIENT, OWN_LEDGER_CONTEXT, &datagram)?;
            for event in self.client.receive(now_ms, &datagram)? {
                match event {
                    Event::Connected => self.client.set_receive_limits(ReceiveLimits::SESSION),
                    Event::Message(message) => {
                        for envelope in server_envelopes(&message.payload)? {
                            delivered.to_client.push(Received {
                                channel: message.channel,
                                envelope,
                            });
                        }
                    }
                    Event::Closed { .. } => delivered.closed = true,
                    Event::ConnectionWarning { .. } => {}
                }
            }
        }
        Ok(delivered)
    }

    /// The ledger, written out.
    ///
    /// # Errors
    ///
    /// Returns [`PipeError::Ledger`] when the ledger cannot be written.
    pub fn into_ledger(mut self) -> Result<W, PipeError> {
        self.ledger.flush()?;
        Ok(self.ledger.into_inner())
    }
}

/// The client carrier of a [`Pipe`], as the bot sends on it ([`Outbox`]).
pub struct ClientSide<'a>(&'a mut Connection);

impl Outbox for ClientSide<'_> {
    fn send_message(
        &mut self,
        channel: u8,
        reliable: bool,
        type_index: u64,
        body: Vec<u8>,
    ) -> Result<(), RepError> {
        self.0
            .send(channel, reliable, &client_payload(type_index, body)?)?;
        Ok(())
    }

    fn send_raw(&mut self, channel: u8, reliable: bool, payload: &[u8]) -> Result<(), RepError> {
        self.0.send(channel, reliable, payload)?;
        Ok(())
    }

    fn close(&mut self) -> Result<(), RepError> {
        self.0.close()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use nw_capture::{connection_messages, connections};
    use nw_carrier::MESSAGE_CHANNEL;
    use nw_reflect::{Envelope, TypeId};

    use super::*;

    const START_MS: u64 = 1_000;
    const STEP_MS: u64 = 10;
    const MAX_STEPS: u64 = 20;
    const CLIENT_TYPE: u64 = 4248;
    const CLIENT_BODY: [u8; 3] = [1, 2, 3];
    const SERVER_TYPE: u64 = 1635;
    const SERVER_BODY: [u8; 2] = [7, 8];

    fn connected() -> (Pipe<Vec<u8>>, u64) {
        let mut pipe = Pipe::new(START_MS, LedgerWriter::new(Vec::new()));
        let mut now = START_MS;
        while !pipe.is_connected() {
            assert!(now < START_MS + MAX_STEPS * STEP_MS, "no connect");
            pipe.exchange(now).expect("exchange");
            now += STEP_MS;
        }
        (pipe, now)
    }

    #[test]
    fn a_bot_message_reaches_the_server_as_its_envelope() {
        let (mut pipe, now) = connected();
        pipe.client()
            .send_message(MESSAGE_CHANNEL, true, CLIENT_TYPE, CLIENT_BODY.to_vec())
            .expect("send");
        let delivered = pipe.exchange(now).expect("exchange");
        let envelopes: Vec<Envelope> = delivered
            .to_server
            .iter()
            .map(|bytes| Envelope::decode(bytes).expect("envelope"))
            .collect();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].type_index(), Some(CLIENT_TYPE));
        assert_eq!(envelopes[0].body, CLIENT_BODY);
    }

    #[test]
    fn a_server_message_reaches_the_bot_and_both_ways_are_in_the_ledger() {
        let (mut pipe, now) = connected();
        let envelope = Envelope::message(TypeId::FileSlot(SERVER_TYPE), SERVER_BODY.to_vec())
            .encode()
            .expect("envelope");
        pipe.send_server(MESSAGE_CHANNEL, true, &[envelope])
            .expect("send");
        let delivered = pipe.exchange(now).expect("exchange");
        assert_eq!(delivered.to_client.len(), 1);
        assert_eq!(delivered.to_client[0].channel, MESSAGE_CHANNEL);
        assert_eq!(
            delivered.to_client[0].envelope.type_index(),
            Some(SERVER_TYPE)
        );
        pipe.client()
            .send_message(MESSAGE_CHANNEL, true, CLIENT_TYPE, CLIENT_BODY.to_vec())
            .expect("send");
        pipe.exchange(now + STEP_MS).expect("exchange");
        let ledger = pipe.into_ledger().expect("ledger");
        let spans = connections(&ledger).expect("connections");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].first_ms, START_MS);
        let read = connection_messages(&ledger, spans[0].id).expect("messages");
        assert!(read.failures.is_empty());
        let directions: Vec<u32> = read
            .messages
            .iter()
            .map(|message| message.direction)
            .collect();
        assert_eq!(directions, [SERVER_TO_CLIENT, CLIENT_TO_SERVER]);
        assert_eq!(read.messages[0].time_ms, now);
        assert_eq!(read.messages[1].time_ms, now + STEP_MS);
    }

    #[test]
    fn a_closed_bot_closes_its_side() {
        let (mut pipe, now) = connected();
        pipe.client().close().expect("close");
        pipe.exchange(now).expect("exchange");
        assert!(pipe.is_closed());
    }
}
