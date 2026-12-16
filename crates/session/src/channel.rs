//! Established encrypted channel: nonce counter per direction, seal/open.

use rv_crypto::Session;
use rv_proto::{
    ControlMessage, ControlPacket, InputEvent, InputPacket, OuterHeader, Packet, NONCE_MAX,
    OUTER_HEADER_LEN,
};

use crate::{DatagramIo, Result, SessionError};

pub(crate) struct Channel {
    session: Session,
    session_id: u32,
    tx_nonce: u64,
    ctrl_seq: u16,
    input_seq: u16,
    tx_inner: Vec<u8>,
    tx_scratch: Vec<u8>,
    tx_out: Vec<u8>,
    rx_plain: Vec<u8>,
}

impl Channel {
    pub fn new(session: Session, session_id: u32) -> Self {
        Self {
            session,
            session_id,
            tx_nonce: 0,
            ctrl_seq: 0,
            input_seq: 0,
            tx_inner: Vec::with_capacity(1280),
            tx_scratch: Vec::new(),
            tx_out: Vec::with_capacity(OUTER_HEADER_LEN + 1300),
            rx_plain: Vec::with_capacity(2048),
        }
    }

    pub fn seal_into(&mut self, packet: &Packet, out: &mut Vec<u8>) -> Result<()> {
        if self.tx_nonce > NONCE_MAX {
            return Err(SessionError::NonceExhausted);
        }
        let nonce = self.tx_nonce;
        out.clear();
        OuterHeader::new(self.session_id, packet.packet_type(), nonce).encode(out)?;
        self.tx_inner.clear();
        packet.encode(&mut self.tx_inner)?;
        let (aad, rest) = out.split_at(OUTER_HEADER_LEN);
        let _ = rest;
        // Copy 12-byte outer header onto stack so `out` can be mutated for ciphertext append.
        let mut aad_hdr = [0u8; OUTER_HEADER_LEN];
        aad_hdr.copy_from_slice(aad);
        self.session
            .seal_into(nonce, &aad_hdr, &self.tx_inner, &mut self.tx_scratch, out)?;
        self.tx_nonce += 1;
        Ok(())
    }

    pub fn send_packet<I: DatagramIo>(&mut self, packet: &Packet, io: &mut I) -> Result<()> {
        let mut out = std::mem::take(&mut self.tx_out);
        let res = self.seal_into(packet, &mut out);
        if res.is_ok() {
            io.send(&out);
        }
        self.tx_out = out;
        res
    }

    pub fn open(&mut self, datagram: &[u8]) -> Result<Packet> {
        let (hdr, n) = OuterHeader::decode(datagram)?;
        if hdr.session_id != self.session_id {
            return Err(SessionError::SessionId);
        }
        let plain = self
            .session
            .open_into(hdr.nonce_counter, &datagram[..n], &datagram[n..], &mut self.rx_plain)?;
        let (pkt, _) = Packet::decode(hdr.packet_type, plain)?;
        Ok(pkt)
    }

    pub fn send_control<I: DatagramIo>(&mut self, message: ControlMessage, io: &mut I) -> Result<()> {
        let ctrl_seq = self.ctrl_seq;
        let res = self.send_packet(&Packet::Control(ControlPacket { ctrl_seq, message }), io);
        if res.is_ok() {
            self.ctrl_seq = self.ctrl_seq.wrapping_add(1);
        }
        res
    }

    pub fn send_input<I: DatagramIo>(&mut self, event: InputEvent, io: &mut I) -> Result<()> {
        let input_seq = self.input_seq;
        let res = self.send_packet(
            &Packet::Input(InputPacket {
                input_seq,
                flags: 0,
                event,
            }),
            io,
        );
        if res.is_ok() {
            self.input_seq = self.input_seq.wrapping_add(1);
        }
        res
    }
}

pub(crate) fn random_session_id() -> Result<u32> {
    loop {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).map_err(|_| SessionError::Random)?;
        let id = u32::from_be_bytes(b);
        if id != 0 {
            return Ok(id);
        }
    }
}
