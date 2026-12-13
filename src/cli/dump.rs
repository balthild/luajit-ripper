//! Reading a dump and decompiling it.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use luajit_ripper::{Decompiled, Error as DecompileError, Options, bytecode, decompile_in};

use crate::cli::DumpError;
use crate::cli::allocator::with_allocator;

/// Reads a dump and decompiles it.
///
/// The allocator is the calling thread's, and is handed back empty: everything
/// that has to outlive the call is copied out first, the walk over the chunk
/// being the last thing done while the nodes are still there.
pub fn decompile(file: &Path, options: &Options) -> Result<Decompiled, DumpError> {
    let data = fs::read(file).map_err(DumpError::Read)?;
    with_allocator(|alloc| decompile_in(alloc, &data, options).map_err(DumpError::Decompile))
}

/// The name of the chunk in `file`, read from the header alone.
///
/// `--module-structure` names the output after the module path in the dump, so
/// deciding whether a dump is already decompiled means knowing its name first —
/// and reading the whole dump to find it out would defeat the point of skipping
/// it. Only the header is parsed here, and only for that question.
///
/// A header that cannot be read gives no name: the dump is not skipped, and the
/// decompile that follows is what fails and says why.
pub fn chunk_name(file: &Path) -> Option<String> {
    let mut file = File::open(file).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];

    loop {
        let read = file.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);

        let result = with_allocator(|alloc| {
            let mut reader = bytecode::Reader::new(&buf);
            bytecode::header::read(alloc, &mut reader).map(|header| header.name.map(str::to_owned))
        });

        match result {
            Ok(name) => return name,
            Err(DecompileError::Truncated { .. }) => continue,
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dump(bytes: &[u8]) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "luajit-ripper-dump-test-{}-{id}.ljbc",
            std::process::id()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn header_bytes(flags: u8, name: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x1b, b'L', b'J', 2, flags];
        if flags & 0x02 == 0 {
            let mut len = name.len();
            while len >= 0x80 {
                bytes.push((len as u8 & 0x7f) | 0x80);
                len >>= 7;
            }
            bytes.push(len as u8);
            bytes.extend_from_slice(name);
        }
        bytes
    }

    #[test]
    fn chunk_name_reads_short_and_long_headers() {
        let short = temp_dump(&header_bytes(0x08, b"@modules/short.lua"));
        assert_eq!(chunk_name(&short).as_deref(), Some("@modules/short.lua"));
        let _ = fs::remove_file(short);

        let long_name = format!("@{}.lua", "segment/".repeat(100));
        let long = temp_dump(&header_bytes(0x08, long_name.as_bytes()));
        assert_eq!(chunk_name(&long).as_deref(), Some(long_name.as_str()));
        let _ = fs::remove_file(long);
    }

    #[test]
    fn chunk_name_returns_none_for_stripped_or_invalid_files() {
        let stripped = temp_dump(&header_bytes(0x0a, b"ignored"));
        assert_eq!(chunk_name(&stripped), None);
        let _ = fs::remove_file(stripped);

        let truncated = temp_dump(&[0x1b, b'L', b'J', 2, 0x08, 0x10, b'@']);
        assert_eq!(chunk_name(&truncated), None);
        let _ = fs::remove_file(truncated);

        let bad_magic = temp_dump(b"not a dump");
        assert_eq!(chunk_name(&bad_magic), None);
        let _ = fs::remove_file(bad_magic);
    }
}
