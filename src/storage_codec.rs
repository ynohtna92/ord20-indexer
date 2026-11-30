//! Physical value encoding. Logical keys/values and every protocol hash stay unchanged.
use crate::types::{Coin, Mark};
use anyhow::{bail, ensure, Context, Result};
use std::{borrow::Cow, cell::RefCell};

pub(crate) const MAX_VALUE_BYTES: usize = 256 * 1024 * 1024;
// Frozen dictionary bytes are part of packed-v1, independent of protocol rules.
const DICTIONARY: &[u8] = br#"inscription_id inscription_number block_height block_hash transaction action data available reserved overall_balance available_balance current_holder_pkscript current_holder_wallet genesis_height event_type mint-inscribe transfer-inscribe transfer-transfer tick original_tick amount parent_id pkscript owner script address name namespace deployment maximum minted mint_limit decimals holders settled sender receiver cursed vindicated sequence number location outpoint offset Litecoin Mainnet"#;

thread_local! {
    static COMPRESSOR: RefCell<zstd::bulk::Compressor<'static>> = RefCell::new(zstd::bulk::Compressor::with_dictionary(3, DICTIONARY).expect("initialize packed-v1 compressor"));
    static DECOMPRESSOR: RefCell<zstd::bulk::Decompressor<'static>> = RefCell::new(zstd::bulk::Decompressor::with_dictionary(DICTIONARY).expect("initialize packed-v1 decompressor"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Raw,
    Packed,
    Normalized,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw-v1",
            Self::Packed => "packed-v1",
            Self::Normalized => "normalized-v1",
        }
    }
    pub fn parse(bytes: Option<&[u8]>) -> Result<Self> {
        match bytes {
            None | Some(b"raw-v1") => Ok(Self::Raw),
            Some(b"packed-v1") => Ok(Self::Packed),
            Some(b"normalized-v1") => Ok(Self::Normalized),
            _ => bail!("unsupported physical storage format"),
        }
    }
    pub fn schema(self) -> u32 {
        match self {
            Self::Raw => 4,
            Self::Packed => 5,
            Self::Normalized => 6,
        }
    }
    pub fn key<'a>(self, key: &'a [u8]) -> Cow<'a, [u8]> {
        if self == Self::Normalized {
            Cow::Owned(crate::normalized::key(key))
        } else {
            Cow::Borrowed(key)
        }
    }
    pub fn logical_key<'a>(self, key: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        if self == Self::Normalized {
            crate::normalized::logical_key(key)
        } else {
            Ok(Cow::Borrowed(key))
        }
    }
    pub fn encode<'a>(self, key: &[u8], value: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        if self == Self::Raw {
            return Ok(Cow::Borrowed(value));
        }
        ensure!(
            value.len() <= MAX_VALUE_BYTES,
            "state value exceeds storage limit"
        );
        let coin = if key.len() == 37 && key.first() == Some(&b'u') {
            pack_coin(value)?.filter(|packed| packed.len() < value.len())
        } else {
            None
        };
        let (tag, bytes) = coin.as_deref().map(|c| (2u8, c)).unwrap_or((0, value));
        let mut result = Vec::with_capacity(bytes.len() + 1);
        if bytes.len() >= 128 {
            let compressed = COMPRESSOR.with(|c| c.borrow_mut().compress(bytes))?;
            if compressed.len() + 5 + 16 < bytes.len() + 1 {
                result.push(tag + 1);
                result.extend((bytes.len() as u32).to_le_bytes());
                result.extend(compressed);
                return Ok(Cow::Owned(result));
            }
        }
        result.push(tag);
        result.extend(bytes);
        Ok(Cow::Owned(result))
    }
    pub fn decode<'a>(self, key: &[u8], value: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        if self == Self::Raw {
            return Ok(Cow::Borrowed(value));
        }
        let (tag, unpacked) = Self::payload(value)?;
        if tag >= 2 {
            ensure!(
                key.len() == 37 && key.first() == Some(&b'u'),
                "compact coin under a non-coin key"
            );
            Ok(Cow::Owned(unpack_coin(&unpacked)?))
        } else {
            Ok(unpacked)
        }
    }
    fn payload(value: &[u8]) -> Result<(u8, Cow<'_, [u8]>)> {
        let (&tag, payload) = value.split_first().context("empty packed value")?;
        ensure!(
            payload.len() <= MAX_VALUE_BYTES + 4,
            "packed value exceeds storage limit"
        );
        let unpacked = match tag {
            0 | 2 => Cow::Borrowed(payload),
            1 | 3 => {
                let length = u32::from_le_bytes(
                    payload
                        .get(..4)
                        .context("truncated compressed value")?
                        .try_into()?,
                ) as usize;
                ensure!(
                    length <= MAX_VALUE_BYTES,
                    "compressed value exceeds storage limit"
                );
                let decoded =
                    DECOMPRESSOR.with(|d| d.borrow_mut().decompress(&payload[4..], length))?;
                ensure!(decoded.len() == length, "compressed value length mismatch");
                Cow::Owned(decoded)
            }
            _ => bail!("invalid packed value tag"),
        };
        Ok((tag, unpacked))
    }
    pub fn native_value(self, key: &[u8], value: &[u8]) -> Result<u64> {
        let (tag, payload) = if self == Self::Raw {
            (0, Cow::Borrowed(value))
        } else {
            Self::payload(value)?
        };
        if tag >= 2 {
            ensure!(
                key.len() == 37 && key.first() == Some(&b'u'),
                "compact coin under a non-coin key"
            );
            take_varint(&mut payload.as_ref())
        } else {
            Ok(u64::from_le_bytes(
                payload
                    .get(..8)
                    .context("truncated native value")?
                    .try_into()?,
            ))
        }
    }
    pub fn coin(self, key: &[u8], value: &[u8]) -> Result<Coin> {
        let (tag, payload) = if self == Self::Raw {
            (0, Cow::Borrowed(value))
        } else {
            Self::payload(value)?
        };
        if tag >= 2 {
            ensure!(
                key.len() == 37 && key.first() == Some(&b'u'),
                "compact coin under a non-coin key"
            );
            let (value, _, inscriptions) = unpack_coin_parts(&payload)?;
            Ok(Coin {
                value,
                inscriptions,
            })
        } else {
            let value = u64::from_le_bytes(payload.get(..8).context("truncated coin")?.try_into()?);
            let inscriptions = if payload.len() == 8 {
                Vec::new()
            } else {
                bincode::deserialize(&payload[8..])?
            };
            Ok(Coin {
                value,
                inscriptions,
            })
        }
    }
}

fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}
fn take_varint(input: &mut &[u8]) -> Result<u64> {
    let mut n = 0u64;
    for shift in (0..=63).step_by(7) {
        let (&byte, rest) = input.split_first().context("truncated compact integer")?;
        *input = rest;
        ensure!(shift != 63 || byte <= 1, "compact integer overflow");
        n |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            ensure!(shift == 0 || byte != 0, "noncanonical compact integer");
            return Ok(n);
        }
    }
    bail!("compact integer overflow")
}
fn pack_coin(value: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(native) = value.get(..8) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    varint(u64::from_le_bytes(native.try_into()?), &mut out);
    if value.len() == 8 {
        out.push(0);
        return Ok(Some(out));
    }
    let marks: Vec<Mark> = bincode::deserialize(&value[8..])?;
    if bincode::serialized_size(&marks)? != (value.len() - 8) as u64 {
        return Ok(None);
    }
    out.push(1);
    varint(marks.len() as u64, &mut out);
    for mark in marks {
        let Some((tx, index)) = mark.id.split_once('i') else {
            return Ok(None);
        };
        let Ok(index) = index.parse::<u32>() else {
            return Ok(None);
        };
        let Ok(tx) = hex::decode(tx) else {
            return Ok(None);
        };
        if tx.len() != 32 || format!("{}i{index}", hex::encode(&tx)) != mark.id {
            return Ok(None);
        }
        out.extend(tx);
        varint(u64::from(index), &mut out);
        varint(
            ((mark.number as u64) << 1) ^ ((mark.number >> 63) as u64),
            &mut out,
        );
        varint(mark.sequence, &mut out);
        varint(mark.offset, &mut out);
        out.push(
            u8::from(mark.cursed)
                | (u8::from(mark.vindicated) << 1)
                | (u8::from(mark.tracked) << 2),
        );
    }
    Ok(Some(out))
}
fn unpack_coin(input: &[u8]) -> Result<Vec<u8>> {
    let (value, header, marks) = unpack_coin_parts(input)?;
    let mut result = value.to_le_bytes().to_vec();
    if header {
        result.extend(bincode::serialize(&marks)?);
    }
    Ok(result)
}
fn unpack_coin_parts(mut input: &[u8]) -> Result<(u64, bool, Vec<Mark>)> {
    let value = take_varint(&mut input)?;
    let (&header, rest) = input.split_first().context("missing compact coin header")?;
    input = rest;
    if header == 0 {
        ensure!(input.is_empty(), "trailing compact coin bytes");
        return Ok((value, false, Vec::new()));
    }
    ensure!(header == 1, "invalid compact coin header");
    let count = usize::try_from(take_varint(&mut input)?)?;
    ensure!(
        count <= input.len() / 37,
        "compact coin count exceeds payload"
    );
    let mut marks = Vec::with_capacity(count);
    for _ in 0..count {
        let tx = input
            .get(..32)
            .context("truncated compact inscription id")?;
        let tx = hex::encode(tx);
        input = &input[32..];
        let index = u32::try_from(take_varint(&mut input)?)?;
        let number = take_varint(&mut input)?;
        let number = ((number >> 1) as i64) ^ -((number & 1) as i64);
        let sequence = take_varint(&mut input)?;
        let offset = take_varint(&mut input)?;
        let (&flags, rest) = input.split_first().context("missing compact flags")?;
        ensure!(flags <= 7, "invalid compact flags");
        input = rest;
        marks.push(Mark {
            id: format!("{tx}i{index}"),
            number,
            sequence,
            offset,
            cursed: flags & 1 != 0,
            vindicated: flags & 2 != 0,
            tracked: flags & 4 != 0,
        });
    }
    ensure!(input.is_empty(), "trailing compact coin bytes");
    ensure!(
        bincode::serialized_size(&marks)? <= (MAX_VALUE_BYTES - 8) as u64,
        "decoded coin exceeds storage limit"
    );
    Ok((value, true, marks))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_v1_dictionary_and_binary_layout_are_frozen() {
        use bitcoin::hashes::{sha256, Hash};
        assert_eq!(
            sha256::Hash::hash(DICTIONARY).to_string(),
            "759ee0307055cf7e8d2a94746783f571b5b2aa04dbe197284fbcd8538e441b99"
        );
        let mark = Mark {
            id: format!("{}i7", "ab".repeat(32)),
            number: -2,
            sequence: 300,
            offset: 0,
            cursed: true,
            vindicated: false,
            tracked: true,
        };
        let mut original = 500u64.to_le_bytes().to_vec();
        original.extend(bincode::serialize(&vec![mark]).unwrap());
        let mut expected = vec![2, 244, 3, 1, 1];
        expected.extend([0xab; 32]);
        expected.extend([7, 3, 172, 2, 0, 5]);
        let key = [b'u'; 37];
        assert_eq!(
            Format::Packed.encode(&key, &original).unwrap().as_ref(),
            expected
        );
        assert_eq!(Format::Packed.native_value(&key, &expected).unwrap(), 500);
        assert_eq!(
            Format::Packed.coin(&key, &expected).unwrap().inscriptions[0].number,
            -2
        );
    }
    #[test]
    fn packed_values_roundtrip_binary_json_and_extreme_coin_fields() {
        let key = [b'u'; 37];
        for number in [i64::MIN, -1, 0, i64::MAX] {
            let marks = vec![Mark {
                id: format!("{}i{}", "ab".repeat(32), u32::MAX),
                number,
                sequence: u64::MAX,
                offset: u64::MAX,
                cursed: true,
                vindicated: true,
                tracked: true,
            }];
            let mut original = u64::MAX.to_le_bytes().to_vec();
            original.extend(bincode::serialize(&marks).unwrap());
            let packed = Format::Packed.encode(&key, &original).unwrap();
            assert!(packed.len() < original.len());
            assert_eq!(
                Format::Packed.decode(&key, &packed).unwrap().as_ref(),
                original
            );
        }
        for value in [
            Vec::new(),
            vec![0, 1, 2, 3],
            br#"{"overall_balance":"123","available_balance":"123"}"#.repeat(100),
            42u64.to_le_bytes().to_vec(),
        ] {
            let key = if value.len() == 8 {
                key.as_slice()
            } else {
                b"json"
            };
            let packed = Format::Packed.encode(key, &value).unwrap();
            assert_eq!(Format::Packed.decode(key, &packed).unwrap().as_ref(), value);
        }
    }
    #[test]
    fn malformed_packed_data_fails_closed() {
        for bytes in [
            vec![],
            vec![4],
            vec![1, 255, 255, 255, 255],
            vec![2, 128],
            vec![2, 0, 1, 255],
            vec![2, 0, 0, 1],
        ] {
            assert!(Format::Packed.decode(&[b'u'; 37], &bytes).is_err());
        }
    }
}
