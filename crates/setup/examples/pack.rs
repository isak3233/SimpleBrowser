//! Packs `simplebrowser.exe` and `libmpv-2.dll` (compressed with XZ) onto the compiled
//! `SimpleBrowser-Setup.exe` stub to produce the final self-contained installer.
//!
//! Usage:
//!   pack [--preset N] <stub.exe> <output.exe> <file1> [file2 ...]

use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process;

use lzma_rust2::{XzOptions, XzWriter};
use sb_setup::payload::{Entry, MAGIC, Payload, index_line};
use sha2::{Digest, Sha256};

const CHUNK: usize = 128 * 1024;

fn main() {
    if let Err(err) = run() {
        eprintln!("pack: {err}");
        process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1).peekable();
    let mut preset: u32 = 3;

    if let Some(arg) = args.peek()
        && arg == "--preset"
    {
        args.next();
        let val = args
            .next()
            .ok_or_else(|| "saknar värde för --preset".to_string())?;
        preset = val
            .to_string_lossy()
            .parse::<u32>()
            .map_err(|_| "ogiltigt värde för --preset (0-9)".to_string())?;
        if preset > 9 {
            return Err("--preset måste vara 0-9".into());
        }
    }

    let stub_path: PathBuf = args
        .next()
        .ok_or_else(|| "användning: pack [--preset N] <stub.exe> <output.exe> <filer...>".to_string())?
        .into();
    let out_path: PathBuf = args
        .next()
        .ok_or_else(|| "saknar output.exe".to_string())?
        .into();
    let inputs: Vec<PathBuf> = args.map(PathBuf::from).collect();
    if inputs.is_empty() {
        return Err("ange minst en fil att packa".into());
    }

    // Write into a temporary file next to out_path, then rename into place.
    let tmp_path = out_path.with_extension("exe.packing");
    if let Some(parent) = tmp_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
    }

    let result = pack_into(&stub_path, &tmp_path, &inputs, preset);
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Verify the packed payload before replacing the final output.
    let payload = Payload::open(&tmp_path)
        .map_err(|e| format!("verifiering misslyckades: {}", e.message))?
        .ok_or_else(|| "verifiering misslyckades: saknar payload".to_string())?;
    if payload.entries.len() != inputs.len() {
        let _ = fs::remove_file(&tmp_path);
        return Err("verifiering misslyckades: fel antal filer i index".into());
    }

    if out_path.exists() {
        fs::remove_file(&out_path).map_err(|e| format!("kunde inte ta bort befintlig fil: {e}"))?;
    }
    fs::rename(&tmp_path, &out_path).map_err(|e| format!("kunde inte flytta output: {e}"))?;

    let final_size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let raw_total = payload.total_size();
    println!(
        "Packade {} ({} filer, {:.1} MB -> {:.1} MB)",
        out_path.display(),
        payload.entries.len(),
        raw_total as f64 / (1024.0 * 1024.0),
        final_size as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}

fn pack_into(stub_path: &Path, out_path: &Path, inputs: &[PathBuf], preset: u32) -> Result<(), String> {
    let mut out = BufWriter::new(
        File::create(out_path).map_err(|e| format!("skapa {}: {e}", out_path.display()))?,
    );

    // 1. Copy stub program bytes (stripping any previous payload so re-running is idempotent).
    let stub_copy_len = match Payload::open(stub_path) {
        Ok(Some(existing)) => existing.stub_len,
        _ => fs::metadata(stub_path)
            .map_err(|e| format!("metadata stub {}: {e}", stub_path.display()))?
            .len(),
    };
    let stub = File::open(stub_path)
        .map_err(|e| format!("öppna stub {}: {e}", stub_path.display()))?;
    let stub_len = io::copy(&mut stub.take(stub_copy_len), &mut out)
        .map_err(|e| format!("kopiera stub: {e}"))?;
    if stub_len != stub_copy_len {
        return Err("kunde inte läsa hela stub-filen".into());
    }
    out.flush().map_err(|e| format!("flush stub: {e}"))?;

    let mut raw_out = out
        .into_inner()
        .map_err(|e| format!("into_inner: {}", e.error()))?;

    // 2. Append each file compressed with XZ while hashing the uncompressed stream.
    let mut index = String::new();
    let mut buf = vec![0u8; CHUNK];

    for input in inputs {
        let name = input
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("ogiltigt filnamn: {}", input.display()))?
            .to_string();

        let offset = raw_out
            .stream_position()
            .map_err(|e| format!("stream_position: {e}"))?;

        let mut reader = BufReader::new(
            File::open(input).map_err(|e| format!("öppna {}: {e}", input.display()))?,
        );
        let mut hasher = Sha256::new();
        let mut size = 0u64;

        let mut xz = XzWriter::new(&mut raw_out, XzOptions::with_preset(preset))
            .map_err(|e| format!("XzWriter för {name}: {e}"))?;

        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("läsa {name}: {e}"))?;
            if n == 0 {
                break;
            }
            size += n as u64;
            hasher.update(&buf[..n]);
            xz.write_all(&buf[..n])
                .map_err(|e| format!("komprimera {name}: {e}"))?;
        }
        xz.finish()
            .map_err(|e| format!("avsluta xz för {name}: {e}"))?;

        let end = raw_out
            .stream_position()
            .map_err(|e| format!("stream_position efter {name}: {e}"))?;
        let packed = end - offset;
        let sha256: [u8; 32] = hasher.finalize().into();

        println!(
            "  {name}: {:.1} MB -> {:.1} MB",
            size as f64 / (1024.0 * 1024.0),
            packed as f64 / (1024.0 * 1024.0),
        );

        index.push_str(&index_line(&Entry {
            name,
            offset,
            packed,
            size,
            sha256,
        }));
    }

    // 3. Append index and footer: [index][index_len u64][stub_len u64][magic]
    raw_out
        .write_all(index.as_bytes())
        .map_err(|e| format!("skriva index: {e}"))?;
    raw_out
        .write_all(&(index.len() as u64).to_le_bytes())
        .map_err(|e| format!("skriva index_len: {e}"))?;
    raw_out
        .write_all(&stub_len.to_le_bytes())
        .map_err(|e| format!("skriva stub_len: {e}"))?;
    raw_out
        .write_all(MAGIC)
        .map_err(|e| format!("skriva magic: {e}"))?;
    raw_out.sync_all().map_err(|e| format!("sync_all: {e}"))?;

    Ok(())
}
