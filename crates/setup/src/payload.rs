//! The files appended after the program image:
//! `[program][xz file]...[index][index length u64][program length u64][magic]`.
//! The installed uninstaller is the program part alone.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use lzma_rust2::XzReader;
use sha2::{Digest, Sha256};

use crate::manifest::is_plain_name;
use crate::{Error, Result, exit};

pub const MAGIC: &[u8; 8] = b"SBSETUP1";
const FOOTER: u64 = 24;
const CHUNK: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub offset: u64,
    pub packed: u64,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Debug)]
pub struct Payload {
    path: PathBuf,
    pub stub_len: u64,
    pub entries: Vec<Entry>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

pub fn index_line(e: &Entry) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        e.name,
        e.offset,
        e.packed,
        e.size,
        hex(&e.sha256)
    )
}

fn parse_line(line: &str, data_end: u64) -> Option<Entry> {
    let mut f = line.split('\t');
    let e = Entry {
        name: f.next()?.into(),
        offset: f.next()?.parse().ok()?,
        packed: f.next()?.parse().ok()?,
        size: f.next()?.parse().ok()?,
        sha256: unhex(f.next()?)?,
    };
    let inside = e.offset.checked_add(e.packed)? <= data_end;
    (inside && is_plain_name(&e.name) && f.next().is_none()).then_some(e)
}

fn corrupt() -> Error {
    Error::new(
        exit::BAD_PAYLOAD,
        "Installationsfilen är skadad. Hämta den igen.",
    )
}

impl Payload {
    /// `Ok(None)` for a program without appended files (a plain build or the uninstaller).
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let read = |e: io::Error| Error::io("Kunde inte läsa installationsfilen", e);
        let mut file = File::open(path).map_err(read)?;
        let len = file.metadata().map_err(read)?.len();
        if len < FOOTER {
            return Ok(None);
        }
        let mut footer = [0; FOOTER as usize];
        file.seek(SeekFrom::Start(len - FOOTER)).map_err(read)?;
        file.read_exact(&mut footer).map_err(read)?;
        if &footer[16..] != MAGIC {
            return Ok(None);
        }
        let index_len = u64::from_le_bytes(footer[..8].try_into().unwrap());
        let stub_len = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        let index_at = (len - FOOTER)
            .checked_sub(index_len)
            .ok_or_else(corrupt)?;
        if index_len > 64 * 1024 || stub_len > index_at {
            return Err(corrupt());
        }
        let mut index = vec![0; index_len as usize];
        file.seek(SeekFrom::Start(index_at)).map_err(read)?;
        file.read_exact(&mut index).map_err(read)?;
        let index = String::from_utf8(index).map_err(|_| corrupt())?;
        let entries = index
            .lines()
            .map(|l| parse_line(l, index_at))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(corrupt)?;
        if entries.is_empty() {
            return Err(corrupt());
        }
        Ok(Some(Self {
            path: path.into(),
            stub_len,
            entries,
        }))
    }

    pub fn total_size(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// Unpacks one file as a stream and checks its size and SHA-256.
    pub fn extract(
        &self,
        entry: &Entry,
        out: &mut impl Write,
        progress: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let io = |e: io::Error| Error::io(&format!("Kunde inte packa upp {}", entry.name), e);
        let mut file = File::open(&self.path).map_err(io)?;
        file.seek(SeekFrom::Start(entry.offset)).map_err(io)?;
        let mut reader = XzReader::new(io::BufReader::new(file.take(entry.packed)), false);
        let mut hash = Sha256::new();
        let mut buf = vec![0; CHUNK];
        let mut written = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(|_| corrupt())?;
            if n == 0 {
                break;
            }
            written += n as u64;
            if written > entry.size {
                return Err(corrupt());
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(io)?;
            progress(n as u64);
        }
        if written != entry.size || hash.finalize()[..] != entry.sha256 {
            return Err(corrupt());
        }
        Ok(())
    }

    /// Writes the program without the appended files.
    pub fn copy_stub(&self, out: &mut impl Write) -> Result<()> {
        let io = |e: io::Error| Error::io("Kunde inte skapa avinstallationsprogrammet", e);
        let file = File::open(&self.path).map_err(io)?;
        let n = io::copy(&mut file.take(self.stub_len), out).map_err(io)?;
        if n != self.stub_len {
            return Err(corrupt());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::win::test_dir;
    use lzma_rust2::{XzOptions, XzWriter};
    use std::fs;

    /// Builds a setup file the same way the pack tool does.
    pub(crate) fn fake_setup(path: &Path, stub: &[u8], files: &[(&str, &[u8])]) {
        let mut out = stub.to_vec();
        let mut index = String::new();
        for (name, data) in files {
            let offset = out.len() as u64;
            let mut w = XzWriter::new(&mut out, XzOptions::with_preset(1)).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap();
            index.push_str(&index_line(&Entry {
                name: (*name).into(),
                offset,
                packed: out.len() as u64 - offset,
                size: data.len() as u64,
                sha256: Sha256::digest(data).into(),
            }));
        }
        out.extend_from_slice(index.as_bytes());
        out.extend_from_slice(&(index.len() as u64).to_le_bytes());
        out.extend_from_slice(&(stub.len() as u64).to_le_bytes());
        out.extend_from_slice(MAGIC);
        fs::write(path, out).unwrap();
    }

    #[test]
    fn unpacks_verified_files_and_the_stub() {
        let t = test_dir("payload");
        let path = t.path.join("setup.exe");
        let big = vec![7u8; 300_000];
        fake_setup(&path, b"MZstub", &[("a.exe", &big), ("b.txt", b"hej")]);
        let p = Payload::open(&path).unwrap().unwrap();
        assert_eq!(p.total_size(), big.len() as u64 + 3);
        let mut out = Vec::new();
        let mut seen = 0;
        p.extract(&p.entries[0], &mut out, &mut |n| seen += n)
            .unwrap();
        assert_eq!((out, seen), (big, 300_000));
        let mut stub = Vec::new();
        p.copy_stub(&mut stub).unwrap();
        assert_eq!(stub, b"MZstub");
    }

    #[test]
    fn detects_damage_and_plain_programs() {
        let t = test_dir("payload-bad");
        let path = t.path.join("setup.exe");
        fs::write(&path, b"MZ just a program without anything appended").unwrap();
        assert!(Payload::open(&path).unwrap().is_none());

        fake_setup(&path, b"MZ", &[("a.exe", b"content")]);
        let good = Payload::open(&path).unwrap().unwrap();
        let mut wrong = good.entries[0].clone();
        wrong.sha256[0] ^= 1;
        let err = good.extract(&wrong, &mut Vec::new(), &mut |_| {});
        assert_eq!(err.unwrap_err().code, exit::BAD_PAYLOAD);

        let mut data = fs::read(&path).unwrap();
        data[40] ^= 0xff;
        fs::write(&path, data).unwrap();
        let p = Payload::open(&path).unwrap().unwrap();
        assert!(
            p.extract(&p.entries[0], &mut Vec::new(), &mut |_| {})
                .is_err()
        );
    }
}
