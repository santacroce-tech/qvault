//! Minimal, bounds-checked GGUF metadata reader. Used to check that a LoRA
//! adapter is a LoRA adapter for the right architecture before it is ever
//! handed to the inference engine, and to read a base model's architecture
//! and file type (QVAC 0.21 / llm-llamacpp 0.55 fine-tunes only F32, F16,
//! Q4_0 and Q8_0 bases of a few architectures).
//!
//! Only string and integer scalars are returned; arrays (the tokenizer
//! vocabulary) are skipped without being materialised. Every length is
//! checked against the remaining file size, so a crafted file cannot make
//! the reader allocate or seek beyond it.

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub enum MetaValue {
    Str(String),
    Int(i128),
    Float(f64),
    Bool(bool),
}

impl MetaValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            MetaValue::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i128> {
        match self {
            MetaValue::Int(i) => Some(*i),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GgufMeta {
    pub version: u32,
    pub tensor_count: u64,
    pub kv: BTreeMap<String, MetaValue>,
}

impl GgufMeta {
    pub fn get_str(&self, k: &str) -> Option<&str> {
        self.kv.get(k).and_then(|v| v.as_str())
    }
    pub fn architecture(&self) -> Option<&str> {
        self.get_str("general.architecture")
    }
    /// `general.file_type` (llama_ftype): 0 F32, 1 F16, 2 Q4_0, 7 Q8_0, 15 Q4_K_M, …
    pub fn file_type(&self) -> Option<i128> {
        self.kv.get("general.file_type").and_then(|v| v.as_int())
    }
    pub fn is_lora_adapter(&self) -> bool {
        self.get_str("general.type") == Some("adapter") && self.get_str("adapter.type") == Some("lora")
    }
}

const MAX_KEY: u64 = 1024;
const MAX_STR: u64 = 1 << 20;
const MAX_KV: u64 = 100_000;

struct R<T: Read + Seek> {
    r: T,
    pos: u64,
    len: u64,
}

impl<T: Read + Seek> R<T> {
    fn need(&self, n: u64) -> Result<(), String> {
        if self.pos.checked_add(n).map_or(true, |e| e > self.len) {
            Err("truncated GGUF header".into())
        } else {
            Ok(())
        }
    }
    fn bytes(&mut self, n: u64) -> Result<Vec<u8>, String> {
        self.need(n)?;
        let mut b = vec![0u8; n as usize];
        self.r.read_exact(&mut b).map_err(|e| e.kind().to_string())?;
        self.pos += n;
        Ok(b)
    }
    fn skip(&mut self, n: u64) -> Result<(), String> {
        self.need(n)?;
        self.r.seek(SeekFrom::Current(n as i64)).map_err(|e| e.kind().to_string())?;
        self.pos += n;
        Ok(())
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn string(&mut self, max: u64) -> Result<Option<String>, String> {
        let n = self.u64()?;
        if n > max {
            self.skip(n)?;
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&self.bytes(n)?).into_owned()))
    }
}

fn scalar_size(t: u32) -> Option<u64> {
    Some(match t {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4 | 5 | 6 => 4,
        10 | 11 | 12 => 8,
        _ => return None,
    })
}

fn read_value<T: Read + Seek>(r: &mut R<T>, t: u32) -> Result<Option<MetaValue>, String> {
    Ok(Some(match t {
        0 => MetaValue::Int(r.bytes(1)?[0] as i128),
        1 => MetaValue::Int(r.bytes(1)?[0] as i8 as i128),
        2 => MetaValue::Int(u16::from_le_bytes(r.bytes(2)?.try_into().unwrap()) as i128),
        3 => MetaValue::Int(i16::from_le_bytes(r.bytes(2)?.try_into().unwrap()) as i128),
        4 => MetaValue::Int(r.u32()? as i128),
        5 => MetaValue::Int(r.u32()? as i32 as i128),
        6 => MetaValue::Float(f32::from_le_bytes(r.bytes(4)?.try_into().unwrap()) as f64),
        7 => MetaValue::Bool(r.bytes(1)?[0] != 0),
        8 => match r.string(MAX_STR)? {
            Some(s) => MetaValue::Str(s),
            None => return Ok(None),
        },
        9 => {
            let et = r.u32()?;
            let n = r.u64()?;
            if let Some(sz) = scalar_size(et) {
                r.skip(n.checked_mul(sz).ok_or("array too large")?)?;
            } else if et == 8 {
                for _ in 0..n {
                    let l = r.u64()?;
                    r.skip(l)?;
                }
            } else {
                return Err(format!("unsupported GGUF array element type {}", et));
            }
            return Ok(None);
        }
        10 => MetaValue::Int(r.u64()? as i128),
        11 => MetaValue::Int(r.u64()? as i64 as i128),
        12 => MetaValue::Float(f64::from_le_bytes(r.bytes(8)?.try_into().unwrap())),
        _ => return Err(format!("unknown GGUF value type {}", t)),
    }))
}

/// Read the metadata key/values of a GGUF stream of `len` bytes.
pub fn read_meta_from<T: Read + Seek>(reader: T, len: u64) -> Result<GgufMeta, String> {
    let mut r = R { r: reader, pos: 0, len };
    if r.bytes(4)? != b"GGUF" {
        return Err("not a GGUF file".into());
    }
    let version = r.u32()?;
    if !(2..=3).contains(&version) {
        return Err(format!("unsupported GGUF version {}", version));
    }
    let tensor_count = r.u64()?;
    let kv_count = r.u64()?;
    if kv_count > MAX_KV {
        return Err("implausible GGUF metadata count".into());
    }
    let mut kv = BTreeMap::new();
    for _ in 0..kv_count {
        let key = r.string(MAX_KEY)?.ok_or("GGUF key too long")?;
        let t = r.u32()?;
        if let Some(v) = read_value(&mut r, t)? {
            kv.insert(key, v);
        }
    }
    Ok(GgufMeta { version, tensor_count, kv })
}

pub fn read_meta(path: &Path) -> Result<GgufMeta, String> {
    let f = std::fs::File::open(path).map_err(|e| e.kind().to_string())?;
    let len = f.metadata().map_err(|e| e.kind().to_string())?.len();
    read_meta_from(BufReader::new(f), len)
}

/// Architectures the pinned `@qvac/llm-llamacpp@0.55.0` can fine-tune
/// (its finetuning guide; checked against the native error message).
pub const TRAINABLE_ARCHITECTURES: &[&str] = &["qwen3", "qwen35", "qwen35moe", "gemma3", "gemma4"];
/// `general.file_type` values the addon accepts for fine-tuning: F32, F16,
/// Q4_0, Q8_0 (from the addon's own error message; Q4_K_M = 15 is refused).
pub const TRAINABLE_FILE_TYPES: &[i128] = &[0, 1, 2, 7];

/// Why a base model cannot be fine-tuned, or `None` when it can.
pub fn untrainable_reason(meta: &GgufMeta) -> Option<String> {
    match meta.architecture() {
        Some(a) if TRAINABLE_ARCHITECTURES.contains(&a) => {}
        Some(a) => return Some(format!("architecture '{}' cannot be fine-tuned by this engine", a)),
        None => return Some("model has no architecture metadata".into()),
    }
    match meta.file_type() {
        Some(ft) if TRAINABLE_FILE_TYPES.contains(&ft) => None,
        Some(ft) => Some(format!("quantisation type {} cannot be fine-tuned (needs F32, F16, Q4_0 or Q8_0)", ft)),
        None => Some("model has no file-type metadata".into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    /// A small GGUF header with string/int/array metadata (test helper).
    pub(crate) fn build(kv: &[(&str, MetaValue)], with_array: bool) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"GGUF");
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        b.extend_from_slice(&((kv.len() + with_array as usize) as u64).to_le_bytes());
        let s = |b: &mut Vec<u8>, x: &str| {
            b.extend_from_slice(&(x.len() as u64).to_le_bytes());
            b.extend_from_slice(x.as_bytes());
        };
        if with_array {
            s(&mut b, "tokenizer.ggml.tokens");
            b.extend_from_slice(&9u32.to_le_bytes());
            b.extend_from_slice(&8u32.to_le_bytes());
            b.extend_from_slice(&2u64.to_le_bytes());
            s(&mut b, "a");
            s(&mut b, "bc");
        }
        for (k, v) in kv {
            s(&mut b, k);
            match v {
                MetaValue::Str(x) => {
                    b.extend_from_slice(&8u32.to_le_bytes());
                    s(&mut b, x);
                }
                MetaValue::Int(i) => {
                    b.extend_from_slice(&4u32.to_le_bytes());
                    b.extend_from_slice(&(*i as u32).to_le_bytes());
                }
                MetaValue::Float(f) => {
                    b.extend_from_slice(&6u32.to_le_bytes());
                    b.extend_from_slice(&(*f as f32).to_le_bytes());
                }
                MetaValue::Bool(x) => {
                    b.extend_from_slice(&7u32.to_le_bytes());
                    b.push(*x as u8);
                }
            }
        }
        b
    }

    pub(crate) fn lora_header(arch: &str) -> Vec<u8> {
        build(
            &[
                ("general.architecture", MetaValue::Str(arch.into())),
                ("general.type", MetaValue::Str("adapter".into())),
                ("adapter.type", MetaValue::Str("lora".into())),
                ("adapter.lora.alpha", MetaValue::Float(16.0)),
            ],
            false,
        )
    }

    #[test]
    fn reads_scalars_and_skips_arrays() {
        let b = build(
            &[("general.architecture", MetaValue::Str("qwen3".into())), ("general.file_type", MetaValue::Int(7))],
            true,
        );
        let m = read_meta_from(Cursor::new(&b), b.len() as u64).unwrap();
        assert_eq!(m.architecture(), Some("qwen3"));
        assert_eq!(m.file_type(), Some(7));
        assert!(!m.kv.contains_key("tokenizer.ggml.tokens"));
        assert!(untrainable_reason(&m).is_none());
        let lora = lora_header("qwen3");
        let m = read_meta_from(Cursor::new(&lora), lora.len() as u64).unwrap();
        assert!(m.is_lora_adapter());
    }

    #[test]
    fn rejects_bad_files() {
        assert!(read_meta_from(Cursor::new(b"PK\x03\x04xxxxxxxxxxxx"), 16).is_err());
        let mut b = build(&[("general.architecture", MetaValue::Str("qwen3".into()))], false);
        b.truncate(b.len() - 3);
        assert!(read_meta_from(Cursor::new(&b), b.len() as u64).is_err(), "truncated");
        // a string length far beyond the file is refused, not allocated
        let mut huge = build(&[], false);
        huge[16..24].copy_from_slice(&1u64.to_le_bytes());
        huge.extend_from_slice(&(u64::MAX / 2).to_le_bytes());
        assert!(read_meta_from(Cursor::new(&huge), huge.len() as u64).is_err());
    }

    #[test]
    fn trainability() {
        let q4km = build(&[("general.architecture", MetaValue::Str("qwen3".into())), ("general.file_type", MetaValue::Int(15))], false);
        let m = read_meta_from(Cursor::new(&q4km), q4km.len() as u64).unwrap();
        assert!(untrainable_reason(&m).unwrap().contains("quantisation"));
        let qwen2 = build(&[("general.architecture", MetaValue::Str("qwen2".into())), ("general.file_type", MetaValue::Int(7))], false);
        let m = read_meta_from(Cursor::new(&qwen2), qwen2.len() as u64).unwrap();
        assert!(untrainable_reason(&m).unwrap().contains("architecture"));
    }
}
