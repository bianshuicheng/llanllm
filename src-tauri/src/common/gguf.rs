//! 最小 GGUF 元数据读取：用于显存/上下文估算（不加载权重）。
//! 只解析头部 KV；遇到不认识的类型跳过。失败返回 None（调用方按文件大小兜底）。

use serde::Serialize;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct GgufMeta {
    pub arch: Option<String>,
    pub layers: Option<u32>,
    pub ctx_train: Option<u32>,
    pub embd: Option<u32>,
    pub head_count: Option<u32>,
    pub head_count_kv: Option<u32>,
    pub n_tensors: u64,
}

pub fn read_meta(path: &std::path::Path) -> Option<GgufMeta> {
    let f = File::open(path).ok()?;
    let mut r = BufReader::new(f);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    if &magic != b"GGUF" {
        return None;
    }
    let mut buf8 = [0u8; 8];
    let mut buf4 = [0u8; 4];
    r.read_exact(&mut buf4).ok()?;
    let version = u32::from_le_bytes(buf4);
    if version < 2 || version > 3 {
        return None;
    }
    r.read_exact(&mut buf8).ok()?;
    let n_tensors = u64::from_le_bytes(buf8);
    r.read_exact(&mut buf8).ok()?;
    let n_kv = u64::from_le_bytes(buf8);

    let mut meta = GgufMeta { n_tensors, ..Default::default() };
    for _ in 0..n_kv.min(4096) {
        if read_string(&mut r).is_err() {
            return Some(meta);
        }
        let key = match read_string(&mut r) {
            Ok(k) => k,
            Err(_) => return Some(meta),
        };
        let mut t = [0u8; 4];
        if r.read_exact(&mut t).is_err() {
            return Some(meta);
        }
        let ty = u32::from_le_bytes(t);
        match ty {
            0 | 1 => {
                skip(&mut r, 1).ok()?;
            }
            2 | 3 => {
                skip(&mut r, 2).ok()?;
            }
            4 => {
                let mut b = [0u8; 4];
                if r.read_exact(&mut b).is_err() {
                    return Some(meta);
                }
                capture(&mut meta, &key, u32::from_le_bytes(b) as u64);
            }
            5 | 6 => {
                skip(&mut r, 4).ok()?;
            }
            7 => {
                skip(&mut r, 1).ok()?;
            }
            8 => {
                read_string(&mut r).ok()?;
            }
            9 => {
                let mut b = [0u8; 4];
                if r.read_exact(&mut b).is_err() {
                    return Some(meta);
                }
                let at = u32::from_le_bytes(b);
                if r.read_exact(&mut buf8).is_err() {
                    return Some(meta);
                }
                let n = u64::from_le_bytes(buf8);
                if n > 100_000 {
                    return Some(meta);
                }
                let mut ok = true;
                for _ in 0..n.min(100_000) {
                    if skip_typed(&mut r, at).is_err() {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    return Some(meta);
                }
            }
            10 => {
                let mut b = [0u8; 8];
                if r.read_exact(&mut b).is_err() {
                    return Some(meta);
                }
                capture(&mut meta, &key, u64::from_le_bytes(b));
            }
            11 | 12 => {
                skip(&mut r, 8).ok()?;
            }
            _ => return Some(meta),
        }
    }
    Some(meta)
}

fn skip_typed(r: &mut BufReader<File>, ty: u32) -> std::io::Result<()> {
    match ty {
        0 | 1 | 7 => skip(r, 1),
        2 | 3 => skip(r, 2),
        4 | 5 | 6 => skip(r, 4),
        10 | 11 | 12 => skip(r, 8),
        8 => read_string(r).map(|_| ()),
        _ => Ok(()),
    }
}

fn skip(r: &mut BufReader<File>, n: u64) -> std::io::Result<()> {
    r.seek(SeekFrom::Current(n as i64)).map(|_| ())
}

fn read_string(r: &mut BufReader<File>) -> std::io::Result<String> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    let n = u64::from_le_bytes(b);
    if n > 4096 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "string too long"));
    }
    let mut v = vec![0u8; n as usize];
    r.read_exact(&mut v)?;
    Ok(String::from_utf8_lossy(&v).into_owned())
}

fn capture(meta: &mut GgufMeta, key: &str, val: u64) {
    let k = key.to_lowercase();
    match k.as_str() {
        "general.architecture" => {}
        _ => {}
    }
    if k.ends_with("block_count") {
        meta.layers = Some(val as u32);
    } else if k.ends_with("context_length") {
        meta.ctx_train = Some(val as u32);
    } else if k.ends_with("embedding_length") {
        meta.embd = Some(val as u32);
    } else if k.ends_with("head_count_kv") {
        meta.head_count_kv = Some(val as u32);
    } else if k.ends_with("head_count") {
        meta.head_count = Some(val as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn enc_str(w: &mut Vec<u8>, s: &str) {
        w.extend_from_slice(&(s.len() as u64).to_le_bytes());
        w.extend_from_slice(s.as_bytes());
    }
    fn kv_u32(w: &mut Vec<u8>, k: &str, v: u32) {
        enc_str(w, k);
        w.extend_from_slice(&4u32.to_le_bytes());
        w.extend_from_slice(&v.to_le_bytes());
    }
    fn kv_str(w: &mut Vec<u8>, k: &str, v: &str) {
        enc_str(w, k);
        w.extend_from_slice(&8u32.to_le_bytes());
        enc_str(w, v);
    }

    fn write_tmp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("llan-gguf-{}-{}.gguf", name, std::process::id()));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(bytes).unwrap();
        p
    }

    #[test]
    fn parses_minimal_metadata() {
        let mut w = Vec::new();
        w.extend_from_slice(b"GGUF");
        w.extend_from_slice(&3u32.to_le_bytes());
        w.extend_from_slice(&32u64.to_le_bytes()); // n_tensors
        w.extend_from_slice(&5u64.to_le_bytes()); // n_kv
        kv_str(&mut w, "general.architecture", "gemma4");
        kv_u32(&mut w, "gemma4.block_count", 42);
        kv_u32(&mut w, "gemma4.context_length", 4096);
        kv_u32(&mut w, "gemma4.embedding_length", 2560);
        kv_u32(&mut w, "gemma4.attention.head_count_kv", 2);
        let p = write_tmp("ok", &w);
        let m = read_meta(&p).expect("应解析");
        assert_eq!(m.layers, Some(42));
        assert_eq!(m.ctx_train, Some(4096));
        assert_eq!(m.embd, Some(2560));
        assert_eq!(m.head_count_kv, Some(2));
        assert_eq!(m.n_tensors, 32);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn rejects_non_gguf() {
        let p = write_tmp("bad", b"JUNKJUNK");
        assert!(read_meta(&p).is_none());
        let _ = std::fs::remove_file(p);
    }
}
