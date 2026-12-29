// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! An extension written from outside the crate, so only the public surface is
//! in play.

use std::sync::Arc;

use wheel_core::{
    Address, CodecError, EncodedPacket, Extensions, Packet, PacketCodec, Registration,
    RegistryError,
};

struct Reversed;

impl PacketCodec for Reversed {
    fn name(&self) -> &str {
        "reversed"
    }

    fn encode(&self, packet: &dyn Packet) -> Result<EncodedPacket, CodecError> {
        let bytes = packet.body().iter().rev().copied().collect();
        Ok(EncodedPacket::new(packet.from(), packet.to(), bytes))
    }

    fn decode(
        &self,
        from: Option<Address>,
        to: Address,
        bytes: Vec<u8>,
    ) -> Result<Box<dyn Packet>, CodecError> {
        let bytes = bytes.into_iter().rev().collect();
        Ok(Box::new(EncodedPacket::new(from, to, bytes)))
    }
}

fn register(extensions: &mut Extensions) -> Result<(), RegistryError> {
    extensions.register_codec("reversed", Arc::new(Reversed))?;
    Ok(())
}

const REGISTER: Registration = register;

#[test]
fn an_outside_extension_registers_and_is_served() {
    let mut extensions = Extensions::new();
    extensions.install("acme", REGISTER).unwrap();
    let served = extensions.freeze().unwrap();
    assert_eq!(served.codec_names(), ["reversed", "vec"]);

    let codec = served.codec("reversed").unwrap();
    let sent = EncodedPacket::new(None, Address::new("test", "b"), b"abc".to_vec());
    assert_eq!(codec.encode(&sent).unwrap().body(), b"cba");
    let got = codec
        .decode(None, Address::new("test", "b"), b"cba".to_vec())
        .unwrap();
    assert_eq!(got.body(), b"abc");
}

#[test]
fn installing_it_twice_is_an_error_naming_both() {
    let mut extensions = Extensions::new();
    extensions.install("acme", REGISTER).unwrap();
    let error = extensions.install("acme-fork", REGISTER).unwrap_err();
    assert_eq!(
        error.to_string(),
        "codec \"reversed\" is registered by both acme and acme-fork"
    );
}
