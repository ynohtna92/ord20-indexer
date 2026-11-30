//! Minimal ord envelope parser, adapted from ord-litecoin cf15b1ca (CC0-1.0).
//! See THIRD_PARTY.md. The wallet, explorer and ord database are not dependencies.
use bitcoin::{
    opcodes::all::{OP_ENDIF, OP_IF},
    script::{Instruction, Instructions},
    Transaction,
};
use std::{collections::BTreeMap, iter::Peekable};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Payload {
    pub body: Option<Vec<u8>>,
    pub content_type: Option<Vec<u8>>,
    pub content_encoding: Option<Vec<u8>>,
    pub pointer: Option<Vec<u8>>,
    pub parent: Option<Vec<u8>>,
    pub duplicate: bool,
    pub incomplete: bool,
    pub unknown_even: bool,
}

impl Payload {
    /// Decode the protocol parent using its pinned BE index and fixed-width rules.
    pub fn protocol_parent(&self) -> Option<String> {
        use bitcoin::hashes::Hash;
        let bytes = self.parent.as_ref()?;
        if !(32..=36).contains(&bytes.len())
            || (bytes.len() != 36 && bytes.len() > 32 && bytes.last() == Some(&0))
        {
            return None;
        }
        let txid = bitcoin::Txid::from_slice(&bytes[..32]).ok()?;
        let mut index = [0; 4];
        index[..bytes.len() - 32].copy_from_slice(&bytes[32..]);
        Some(format!("{txid}i{}", u32::from_be_bytes(index)))
    }
    pub fn parent(&self) -> Option<String> {
        use bitcoin::hashes::Hash;
        let bytes = self.parent.as_ref()?;
        if !(32..=36).contains(&bytes.len()) || (bytes.len() > 32 && bytes.last() == Some(&0)) {
            return None;
        }
        let txid = bitcoin::Txid::from_slice(&bytes[..32]).ok()?;
        let mut index = [0; 4];
        index[..bytes.len() - 32].copy_from_slice(&bytes[32..]);
        Some(format!("{txid}i{}", u32::from_le_bytes(index)))
    }
    pub fn pointer(&self) -> Option<u64> {
        let bytes = self.pointer.as_ref()?;
        if bytes.iter().skip(8).any(|byte| *byte != 0) {
            return None;
        }
        let mut value = [0u8; 8];
        for (destination, source) in value.iter_mut().zip(bytes) {
            *destination = *source;
        }
        Some(u64::from_le_bytes(value))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub origin: Option<String>,
    pub input: u32,
    pub offset: u32,
    pub pushnum: bool,
    pub stutter: bool,
    pub payload: Payload,
}

pub fn from_transaction(transaction: &Transaction) -> Vec<Envelope> {
    let mut result = Vec::new();
    for (index, input) in transaction.input.iter().enumerate() {
        #[allow(deprecated)]
        if let Some(script) = input.witness.tapscript() {
            if let Ok(envelopes) = parse(script.instructions(), index as u32) {
                result.extend(envelopes);
            }
        }
    }
    result
}

fn accept<'a>(
    instructions: &mut Peekable<Instructions<'a>>,
    expected: Instruction<'a>,
) -> Result<bool, bitcoin::script::Error> {
    if instructions.peek() == Some(&Ok(expected)) {
        instructions.next().transpose()?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn parse(
    instructions: Instructions<'_>,
    input: u32,
) -> Result<Vec<Envelope>, bitcoin::script::Error> {
    let mut instructions = instructions.peekable();
    let mut envelopes = Vec::new();
    let mut stutter = false;
    while let Some(instruction) = instructions.next().transpose()? {
        if instruction != Instruction::PushBytes((&[]).into()) {
            continue;
        }
        if !accept(&mut instructions, Instruction::Op(OP_IF))?
            || !accept(&mut instructions, Instruction::PushBytes(b"ord".into()))?
        {
            stutter = instructions.peek() == Some(&Ok(Instruction::PushBytes((&[]).into())));
            continue;
        }
        let mut fields = Vec::new();
        let mut pushnum = false;
        let mut complete = false;
        while let Some(instruction) = instructions.next().transpose()? {
            match instruction {
                Instruction::Op(OP_ENDIF) => {
                    complete = true;
                    break;
                }
                Instruction::PushBytes(bytes) => fields.push(bytes.as_bytes().to_vec()),
                Instruction::Op(op)
                    if op.to_u8() == 0x4f || (0x51..=0x60).contains(&op.to_u8()) =>
                {
                    pushnum = true;
                    fields.push(vec![if op.to_u8() == 0x4f {
                        0x81
                    } else {
                        op.to_u8() - 0x50
                    }]);
                }
                _ => break,
            }
        }
        if complete {
            envelopes.push(Envelope {
                origin: None,
                input,
                offset: envelopes.len() as u32,
                pushnum,
                stutter,
                payload: payload(fields),
            });
        }
        stutter = false;
    }
    Ok(envelopes)
}

fn payload(fields: Vec<Vec<u8>>) -> Payload {
    let body = fields
        .iter()
        .enumerate()
        .position(|(index, field)| index % 2 == 0 && field.is_empty());
    let mut values: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
    let header = &fields[..body.unwrap_or(fields.len())];
    for pair in header.chunks_exact(2) {
        values
            .entry(pair[0].clone())
            .or_default()
            .push(pair[1].clone());
    }
    let duplicate = values.values().any(|value| value.len() > 1);
    let mut take = |tag: u8| {
        values.remove(&vec![tag]).and_then(|mut items| {
            if items.is_empty() {
                None
            } else {
                Some(items.remove(0))
            }
        })
    };
    let content_type = take(1);
    let pointer = take(2);
    let parent = take(3);
    // Known ord fields must not accidentally become unrecognized even fields.
    for tag in [5, 7, 11, 13] {
        take(tag);
    }
    let content_encoding = take(9);
    Payload {
        body: body.map(|index| fields[index + 1..].iter().flatten().copied().collect()),
        content_type,
        content_encoding,
        pointer,
        parent,
        duplicate,
        incomplete: !header.len().is_multiple_of(2),
        unknown_even: values
            .keys()
            .any(|tag| tag.first().is_some_and(|byte| byte % 2 == 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::{
        script::{Builder, PushBytesBuf},
        ScriptBuf,
    };
    #[test]
    fn inscription_parent_decodes_little_endian_index_without_truncation() {
        let mut body = Payload {
            parent: Some(vec![1; 32]),
            ..Default::default()
        };
        assert_eq!(body.parent(), Some(format!("{}i0", "01".repeat(32))));
        body.parent.as_mut().unwrap().extend([2, 1]);
        assert_eq!(body.parent(), Some(format!("{}i258", "01".repeat(32))));
        body.parent.as_mut().unwrap().push(0);
        assert!(body.parent().is_none());
        body.parent = Some(vec![1; 37]);
        assert!(body.parent().is_none());
    }
    #[test]
    fn body_and_pointer_are_not_script_offsets() {
        let script = Builder::new()
            .push_int(0)
            .push_opcode(OP_IF)
            .push_slice(b"ord")
            .push_slice([1])
            .push_slice(b"text/plain")
            .push_slice([2])
            .push_slice([7])
            .push_int(0)
            .push_slice(b"alice.ltc")
            .push_opcode(OP_ENDIF)
            .into_script();
        let parsed = parse(script.instructions(), 2).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].input, 2);
        assert_eq!(parsed[0].payload.pointer(), Some(7));
        assert_eq!(
            parsed[0].payload.body.as_deref(),
            Some(b"alice.ltc".as_slice())
        );
        assert!(!parsed[0].pushnum);
        let _ = PushBytesBuf::new();
    }
    #[test]
    fn incomplete_and_unknown_even_fields() {
        let parsed = payload(vec![vec![24], vec![1], vec![1]]);
        assert!(parsed.incomplete && parsed.unknown_even);
        assert!(parse(
            ScriptBuf::from_bytes(vec![0, 0x63, 3, b'o', b'r', b'd']).instructions(),
            0
        )
        .unwrap()
        .is_empty());
    }
    #[test]
    fn oversized_pointer_is_not_truncated() {
        let mut payload = Payload {
            pointer: Some(vec![0; 9]),
            ..Default::default()
        };
        assert_eq!(payload.pointer(), Some(0));
        payload.pointer.as_mut().unwrap()[8] = 1;
        assert_eq!(payload.pointer(), None);
    }
}
