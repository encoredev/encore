//! A `google.protobuf.FileDescriptorSet` held as its encoded bytes.
//!
//! `prost_types::FileDescriptorSet` drops what prost-types does not declare:
//! extension options (`(encore.sensitive)`, any custom option), and descriptor
//! fields newer than it (`debug_redact`, Editions features). The generated
//! metadata types map `.google.protobuf.FileDescriptorSet` here instead, so
//! decoding and re-encoding metadata keeps the set byte for byte. Decode it
//! with prost-types for its structure, or with prost-reflect for its options.
//! Every crate generating metadata types shares it.

use prost::DecodeError;
use prost::bytes::{Buf, BufMut};
use prost::encoding::{
    DecodeContext, WireType, decode_key, decode_varint, encode_key, encode_varint,
};

/// Group nesting deeper than this fails to decode.
const MAX_GROUP_DEPTH: u32 = 100;

/// An encoded `google.protobuf.FileDescriptorSet`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EncodedDescriptorSet(pub Vec<u8>);

impl EncodedDescriptorSet {
    /// The set's structure. Options prost-types does not declare are dropped.
    pub fn decode(&self) -> Result<prost_types::FileDescriptorSet, DecodeError> {
        prost::Message::decode(self.0.as_slice())
    }
}

impl std::fmt::Debug for EncodedDescriptorSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EncodedDescriptorSet({} bytes)", self.0.len())
    }
}

impl prost::Message for EncodedDescriptorSet {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        buf.put_slice(&self.0);
    }

    // Each field is appended as read: repeated occurrences of a message field
    // merge by concatenation.
    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        _ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        copy_field(tag, wire_type, buf, &mut self.0, 0)
    }

    fn encoded_len(&self) -> usize {
        self.0.len()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// Copies one field, its key and value, from `buf` to `out`.
// `DecodeError::new` is deprecated, but it is prost's only way for a
// `Message` implementation to fail with an error of its own.
#[allow(deprecated)]
fn copy_field(
    tag: u32,
    wire_type: WireType,
    buf: &mut impl Buf,
    out: &mut Vec<u8>,
    depth: u32,
) -> Result<(), DecodeError> {
    encode_key(tag, wire_type, out);
    let len = match wire_type {
        WireType::Varint => {
            encode_varint(decode_varint(buf)?, out);
            return Ok(());
        }
        WireType::ThirtyTwoBit => 4,
        WireType::SixtyFourBit => 8,
        WireType::LengthDelimited => {
            let len = decode_varint(buf)?;
            encode_varint(len, out);
            len
        }
        WireType::StartGroup => {
            if depth >= MAX_GROUP_DEPTH {
                return Err(DecodeError::new("recursion limit reached"));
            }
            loop {
                let (inner_tag, inner_wire_type) = decode_key(buf)?;
                if inner_wire_type == WireType::EndGroup {
                    if inner_tag != tag {
                        return Err(DecodeError::new("unexpected end group tag"));
                    }
                    encode_key(inner_tag, inner_wire_type, out);
                    return Ok(());
                }
                copy_field(inner_tag, inner_wire_type, buf, out, depth + 1)?;
            }
        }
        WireType::EndGroup => return Err(DecodeError::new("unexpected end group tag")),
    };
    if len > buf.remaining() as u64 {
        return Err(DecodeError::new("buffer underflow"));
    }
    let mut value = buf.take(len as usize);
    while value.has_remaining() {
        let chunk = value.chunk();
        out.extend_from_slice(chunk);
        let n = chunk.len();
        value.advance(n);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    /// A message holding the set, as the generated metadata types do.
    #[derive(Clone, PartialEq, prost::Message)]
    struct Holder {
        #[prost(message, optional, tag = "1")]
        files: Option<EncodedDescriptorSet>,
    }

    #[test]
    fn unknown_fields_round_trip() {
        // FileDescriptorSet { file: [FileDescriptorProto { name: "a.proto",
        // options: FileOptions { 50000: 1 } }] }, with an unknown fixed32,
        // fixed64 and group at the top level.
        let mut set = Vec::new();
        let mut file = Vec::new();
        encode_key(1, WireType::LengthDelimited, &mut file);
        encode_varint(7, &mut file);
        file.extend_from_slice(b"a.proto");
        let mut options = Vec::new();
        encode_key(50000, WireType::Varint, &mut options);
        encode_varint(1, &mut options);
        encode_key(8, WireType::LengthDelimited, &mut file);
        encode_varint(options.len() as u64, &mut file);
        file.extend_from_slice(&options);
        encode_key(1, WireType::LengthDelimited, &mut set);
        encode_varint(file.len() as u64, &mut set);
        set.extend_from_slice(&file);
        encode_key(900, WireType::ThirtyTwoBit, &mut set);
        set.extend_from_slice(&[1, 2, 3, 4]);
        encode_key(901, WireType::SixtyFourBit, &mut set);
        set.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        encode_key(902, WireType::StartGroup, &mut set);
        encode_key(1, WireType::Varint, &mut set);
        encode_varint(300, &mut set);
        encode_key(902, WireType::EndGroup, &mut set);

        let holder = Holder {
            files: Some(EncodedDescriptorSet(set.clone())),
        };
        let decoded = Holder::decode(holder.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, holder);
        let fds = decoded.files.unwrap().decode().unwrap();
        assert_eq!(fds.file[0].name(), "a.proto");
    }

    #[test]
    fn repeated_occurrences_concatenate() {
        let mut bytes = Holder {
            files: Some(EncodedDescriptorSet(vec![0x0a, 0x00])),
        }
        .encode_to_vec();
        bytes.extend(
            Holder {
                files: Some(EncodedDescriptorSet(vec![0x0a, 0x02, 0x0a, 0x00])),
            }
            .encode_to_vec(),
        );
        let decoded = Holder::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            decoded.files.unwrap().0,
            vec![0x0a, 0x00, 0x0a, 0x02, 0x0a, 0x00]
        );
    }
}
