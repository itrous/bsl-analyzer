//! When is a backend superseded by a newer build of its own executable.
//!
//! The shared-backend identity includes the executable's fingerprint, so every deploy starts
//! a new backend and leaves the old one running for as long as an editor holds its pipe. The
//! workspace lease does not cover this: it yields only to a strictly higher Cargo version, and
//! a rebuild keeps the version.
//!
//! The rule is by modification time of the executable file: a backend is superseded when the
//! executable its launcher now resolves has a STRICTLY newer mtime than the one this process
//! was started from, and its content differs (a touched, unchanged file supersedes nothing).
//! The order is total and has no ties to break: two builds with equal mtime do not supersede
//! each other, so neither leaves, and of two different builds only the older one ever does.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

#[cfg(test)]
use super::name::hash_file;
use super::name::{current_exe_path, SharedBackendIdentity};

/// What a backend needs to leave when superseded: how long its clients must be quiet, and
/// the verdict. The verdict is a seam: production reads the executable, a test feeds it.
pub struct SupersedePolicy {
    pub quiet: Duration,
    pub superseded: Box<dyn Fn() -> bool + Send>,
}

/// How long a newer executable must stay unchanged before it is read: a non-atomic deploy
/// (truncating write over the running path) moves the mtime from the first bytes and would
/// otherwise make the backend leave with a half-written file.
const REPLACEMENT_SETTLE: Duration = Duration::from_secs(1);

/// The ordering rule, on its own so that it can be fed both sides.
pub fn exe_supersedes(running: SystemTime, resolved: SystemTime) -> bool {
    resolved > running
}

/// Everything the filesystem reports that can change when the file at the path is replaced
/// or rewritten, so a same-mtime replacement is not mistaken for the cached verdict.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ChangeStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
    #[cfg(unix)]
    ino: u64,
}

fn change_stamp(metadata: &std::fs::Metadata) -> Option<ChangeStamp> {
    let modified = metadata.modified().ok()?;
    let len = metadata.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(ChangeStamp {
            modified,
            len,
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
            ino: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(ChangeStamp { modified, len })
    }
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    true
}

/// A replacement is ready only when the file at the path is a complete executable image
/// of this host platform whose headers, segments and interpreter fit.
fn complete_executable_file(file: &mut std::fs::File, len: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if file.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    let mut header = [0u8; 64];
    let read = file.read(&mut header).unwrap_or(0);
    if read == 0 {
        return false;
    }
    let bytes = &header[..read];
    #[cfg(not(unix))]
    {
        bytes.starts_with(b"MZ") && pe_complete(file, bytes, len)
    }
    #[cfg(target_os = "linux")]
    {
        bytes.starts_with(b"\x7fELF") && elf_complete(file, bytes, len)
    }
    #[cfg(target_os = "macos")]
    {
        const FAT_MACH_O: [&[u8]; 4] = [
            &[0xCA, 0xFE, 0xBA, 0xBE],
            &[0xBE, 0xBA, 0xFE, 0xCA],
            &[0xCA, 0xFE, 0xBA, 0xBF],
            &[0xBF, 0xBA, 0xFE, 0xCA],
        ];
        if FAT_MACH_O.iter().any(|magic| bytes.starts_with(magic)) {
            return fat_macho_complete(file, bytes, len);
        }
        const MACH_O_64: [&[u8]; 2] = [&[0xCF, 0xFA, 0xED, 0xFE], &[0xFE, 0xED, 0xFA, 0xCF]];
        const MACH_O_32: [&[u8]; 2] = [&[0xCE, 0xFA, 0xED, 0xFE], &[0xFE, 0xED, 0xFA, 0xCE]];
        if MACH_O_64.iter().any(|magic| bytes.starts_with(magic)) {
            return mach_o_complete(file, bytes, len, true);
        }
        if MACH_O_32.iter().any(|magic| bytes.starts_with(magic)) {
            return mach_o_complete(file, bytes, len, false);
        }
        false
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = (file, len);
        false
    }
}

#[cfg(target_os = "linux")]
fn elf_complete(file: &mut std::fs::File, header: &[u8], len: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let le = |bytes: &[u8]| -> u64 {
        bytes.iter().rev().fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte))
    };
    let (phoff, phentsize, phnum) = if header.len() >= 64 && header[4] == 2 && header[5] == 1 {
        (le(&header[32..40]), le(&header[54..56]), le(&header[56..58]))
    } else if header.len() >= 52 && header[4] == 1 && header[5] == 1 {
        (le(&header[28..32]), le(&header[42..44]), le(&header[44..46]))
    } else {
        return false;
    };
    if phnum == 0 || phentsize == 0 {
        return false;
    }
    if (header[4] == 2 && phentsize != 56) || (header[4] == 1 && phentsize != 32) {
        return false;
    }
    let e_type = le(&header[16..18]);
    let e_machine = le(&header[18..20]);
    #[cfg(target_arch = "x86_64")]
    let expected_machine = 62;
    #[cfg(target_arch = "aarch64")]
    let expected_machine = 183;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let expected_machine = e_machine;
    if !matches!(e_type, 2 | 3) || e_machine != expected_machine {
        return false;
    }
    let Some(table_end) = phoff.checked_add(phnum.saturating_mul(phentsize)) else {
        return false;
    };
    if len < table_end || phnum > 1024 {
        return false;
    }
    let mut table = vec![0u8; (phnum * phentsize) as usize];
    if file.seek(SeekFrom::Start(phoff)).is_err() || file.read_exact(&mut table).is_err() {
        return false;
    }
    let mut loadable = false;
    for index in 0..phnum as usize {
        let entry = &table[index * phentsize as usize..(index + 1) * phentsize as usize];
        let (p_type, offset, filesz) = if header[4] == 2 {
            if entry.len() < 40 {
                return false;
            }
            (le(&entry[0..4]), le(&entry[8..16]), le(&entry[32..40]))
        } else {
            if entry.len() < 20 {
                return false;
            }
            (le(&entry[0..4]), le(&entry[4..8]), le(&entry[16..20]))
        };
        if p_type == 1 {
            loadable = true;
            if offset.checked_add(filesz).is_none_or(|end| end > len) {
                return false;
            }
        }
        if p_type == 3 {
            if filesz == 0
                || filesz > 4096
                || offset.checked_add(filesz).is_none_or(|end| end > len)
            {
                return false;
            }
            let mut interp = vec![0u8; filesz as usize];
            if file.seek(SeekFrom::Start(offset)).is_err() || file.read_exact(&mut interp).is_err()
            {
                return false;
            }
            let end = interp.iter().position(|b| *b == 0).unwrap_or(interp.len());
            let Ok(path) = std::str::from_utf8(&interp[..end]) else { return false };
            if std::fs::metadata(path).is_err() {
                return false;
            }
        }
    }
    loadable
}

#[cfg(target_os = "macos")]
fn fat_macho_complete(file: &mut std::fs::File, header: &[u8], len: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if header.len() < 8 {
        return false;
    }
    let big = header[0] == 0xCA && header[1] == 0xFE;
    let fat64 = header[3] == 0xBF || header[3] == 0xCA && header[0] == 0xBF;
    let read_u32 = |bytes: &[u8]| -> u32 {
        if big {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
    };
    let read_u64 = |bytes: &[u8]| -> u64 {
        if big {
            u64::from_be_bytes(bytes.try_into().unwrap())
        } else {
            u64::from_le_bytes(bytes.try_into().unwrap())
        }
    };
    let count = read_u32(&header[4..8]) as usize;
    if count == 0 || count > 64 {
        return false;
    }
    let entry_size = if fat64 { 32 } else { 20 };
    let Some(table_end) = 8u64.checked_add((count * entry_size) as u64) else { return false };
    if len < table_end {
        return false;
    }
    let mut table = vec![0u8; count * entry_size];
    if file.seek(SeekFrom::Start(8)).is_err() || file.read_exact(&mut table).is_err() {
        return false;
    }
    for entry in table.as_chunks::<32>().0.iter().take(if fat64 { count } else { 0 }) {
        let offset = read_u64(&entry[8..16]);
        let size = read_u64(&entry[16..24]);
        if offset.checked_add(size).is_none_or(|end| end > len) {
            return false;
        }
    }
    if !fat64 {
        for entry in table.as_chunks::<20>().0 {
            let offset = u64::from(read_u32(&entry[8..12]));
            let size = u64::from(read_u32(&entry[12..16]));
            if offset.checked_add(size).is_none_or(|end| end > len) {
                return false;
            }
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn mach_o_complete(file: &mut std::fs::File, header: &[u8], len: u64, is_64: bool) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let header_len = if is_64 { 32u64 } else { 28u64 };
    if (header.len() as u64) < header_len {
        return false;
    }
    let sizeofcmds_at = if is_64 { 20 } else { 16 };
    let sizeofcmds = u32::from_le_bytes([
        header[sizeofcmds_at],
        header[sizeofcmds_at + 1],
        header[sizeofcmds_at + 2],
        header[sizeofcmds_at + 3],
    ]) as u64;
    let Some(commands_end) = header_len.checked_add(sizeofcmds) else { return false };
    if len < commands_end || sizeofcmds > 1 << 20 {
        return false;
    }
    let mut commands = vec![0u8; sizeofcmds as usize];
    if file.seek(SeekFrom::Start(header_len)).is_err() || file.read_exact(&mut commands).is_err() {
        return false;
    }
    let mut at = 0usize;
    while at + 8 <= commands.len() {
        let cmd = u32::from_le_bytes([
            commands[at],
            commands[at + 1],
            commands[at + 2],
            commands[at + 3],
        ]);
        let cmdsize = u32::from_le_bytes([
            commands[at + 4],
            commands[at + 5],
            commands[at + 6],
            commands[at + 7],
        ]) as usize;
        if cmdsize < 8 || at + cmdsize > commands.len() {
            return false;
        }
        let entry = &commands[at..at + cmdsize];
        if is_64 && cmd == 0x19 && entry.len() >= 48 {
            let fileoff = u64::from_le_bytes(entry[32..40].try_into().unwrap());
            let filesize = u64::from_le_bytes(entry[40..48].try_into().unwrap());
            if filesize > 0 && fileoff.checked_add(filesize).is_none_or(|end| end > len) {
                return false;
            }
        }
        if !is_64 && cmd == 0x1 && entry.len() >= 32 {
            let fileoff = u64::from(u32::from_le_bytes(entry[24..28].try_into().unwrap()));
            let filesize = u64::from(u32::from_le_bytes(entry[28..32].try_into().unwrap()));
            if filesize > 0 && fileoff.checked_add(filesize).is_none_or(|end| end > len) {
                return false;
            }
        }
        at += cmdsize;
    }
    at == commands.len()
}

#[cfg(not(unix))]
fn pe_complete(file: &mut std::fs::File, header: &[u8], len: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if len < 64 || header.len() < 64 {
        return false;
    }
    let lfanew =
        u32::from_le_bytes([header[0x3c], header[0x3d], header[0x3e], header[0x3f]]) as u64;
    let Some(pe_end) = lfanew.checked_add(24) else { return false };
    if len < pe_end {
        return false;
    }
    let mut pe = [0u8; 24];
    if file.seek(SeekFrom::Start(lfanew)).is_err() || file.read_exact(&mut pe).is_err() {
        return false;
    }
    if &pe[..4] != b"PE\0\0" {
        return false;
    }
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    #[cfg(target_arch = "x86_64")]
    let expected_machine = 0x8664;
    #[cfg(target_arch = "aarch64")]
    let expected_machine = 0xaa64;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let expected_machine = machine;
    if machine != expected_machine {
        return false;
    }
    let num_sections = u16::from_le_bytes([pe[6], pe[7]]) as u64;
    let optional_size = u16::from_le_bytes([pe[20], pe[21]]) as u64;
    let Some(headers_end) = pe_end.checked_add(optional_size) else { return false };
    if num_sections == 0 || num_sections > 96 {
        return false;
    }
    let section_table = headers_end;
    let Some(section_end) = section_table.checked_add(num_sections * 40) else { return false };
    if len < section_end {
        return false;
    }
    let mut sections = vec![0u8; (num_sections * 40) as usize];
    if file.seek(SeekFrom::Start(section_table)).is_err() || file.read_exact(&mut sections).is_err()
    {
        return false;
    }
    for section in sections.as_chunks::<40>().0 {
        let raw_size =
            u32::from_le_bytes([section[16], section[17], section[18], section[19]]) as u64;
        let raw_ptr =
            u32::from_le_bytes([section[20], section[21], section[22], section[23]]) as u64;
        if raw_size > 0 && raw_ptr.checked_add(raw_size).is_none_or(|end| end > len) {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn executable_ready(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(path) else { return false };
    let (dev, ino) = (meta.dev(), meta.ino());
    let Ok(procs) = std::fs::read_dir("/proc") else { return true };
    for proc_entry in procs.flatten() {
        let name = proc_entry.file_name();
        let pid = name.to_string_lossy();
        if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_entry.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            let Ok(fd_meta) = std::fs::metadata(fd.path()) else { continue };
            if fd_meta.dev() != dev || fd_meta.ino() != ino {
                continue;
            }
            let fdinfo = proc_entry.path().join("fdinfo").join(fd.file_name());
            // gate-exempt: checking open write flags of the replacement executable, not a source
            let Ok(info) = std::fs::read_to_string(fdinfo) else { continue };
            for line in info.lines() {
                if let Some(flags) = line.strip_prefix("flags:") {
                    if u32::from_str_radix(flags.trim(), 8).is_ok_and(|flags| flags & 3 != 0) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

#[cfg(all(unix, not(target_os = "linux")))]
fn executable_ready(_path: &std::path::Path) -> bool {
    true
}

#[cfg(not(unix))]
fn executable_ready(_path: &std::path::Path) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn fat_macho_complete(file: &mut std::fs::File, header: &[u8], len: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if header.len() < 8 {
        return false;
    }
    let big = header[0] == 0xCA && header[1] == 0xFE;
    let fat64 = header[3] == 0xBF || header[3] == 0xCA && header[0] == 0xBF;
    let read_u32 = |bytes: &[u8]| -> u32 {
        if big {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
    };
    let read_u64 = |bytes: &[u8]| -> u64 {
        if big {
            u64::from_be_bytes(bytes.try_into().unwrap())
        } else {
            u64::from_le_bytes(bytes.try_into().unwrap())
        }
    };
    let count = read_u32(&header[4..8]) as usize;
    if count == 0 || count > 64 {
        return false;
    }
    let entry_size = if fat64 { 32 } else { 20 };
    let Some(table_end) = 8u64.checked_add((count * entry_size) as u64) else { return false };
    if len < table_end {
        return false;
    }
    let mut table = vec![0u8; count * entry_size];
    if file.seek(SeekFrom::Start(8)).is_err() || file.read_exact(&mut table).is_err() {
        return false;
    }
    for entry in table.as_chunks::<32>().0.iter().take(if fat64 { count } else { 0 }) {
        let offset = read_u64(&entry[8..16]);
        let size = read_u64(&entry[16..24]);
        if offset.checked_add(size).is_none_or(|end| end > len) {
            return false;
        }
    }
    if !fat64 {
        for entry in table.as_chunks::<20>().0 {
            let offset = u64::from(read_u32(&entry[8..12]));
            let size = u64::from(read_u32(&entry[12..16]));
            if offset.checked_add(size).is_none_or(|end| end > len) {
                return false;
            }
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn mach_o_complete(file: &mut std::fs::File, header: &[u8], len: u64, is_64: bool) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let header_len = if is_64 { 32u64 } else { 28u64 };
    if u64::from(header.len() as u32) < header_len {
        return false;
    }
    let sizeofcmds_at = if is_64 { 20 } else { 16 };
    let sizeofcmds = u32::from_le_bytes([
        header[sizeofcmds_at],
        header[sizeofcmds_at + 1],
        header[sizeofcmds_at + 2],
        header[sizeofcmds_at + 3],
    ]) as u64;
    let Some(commands_end) = header_len.checked_add(sizeofcmds) else { return false };
    if len < commands_end || sizeofcmds > 1 << 20 {
        return false;
    }
    let mut commands = vec![0u8; sizeofcmds as usize];
    if file.seek(SeekFrom::Start(header_len)).is_err() || file.read_exact(&mut commands).is_err() {
        return false;
    }
    let mut at = 0usize;
    while at + 8 <= commands.len() {
        let cmd = u32::from_le_bytes([
            commands[at],
            commands[at + 1],
            commands[at + 2],
            commands[at + 3],
        ]);
        let cmdsize = u32::from_le_bytes([
            commands[at + 4],
            commands[at + 5],
            commands[at + 6],
            commands[at + 7],
        ]) as usize;
        if cmdsize < 8 || at + cmdsize > commands.len() {
            return false;
        }
        let entry = &commands[at..at + cmdsize];
        if is_64 && cmd == 0x19 && entry.len() >= 48 {
            let fileoff = u64::from_le_bytes(entry[32..40].try_into().unwrap());
            let filesize = u64::from_le_bytes(entry[40..48].try_into().unwrap());
            if filesize > 0 && fileoff.checked_add(filesize).is_none_or(|end| end > len) {
                return false;
            }
        }
        if !is_64 && cmd == 0x1 && entry.len() >= 32 {
            let fileoff = u64::from(u32::from_le_bytes(entry[24..28].try_into().unwrap()));
            let filesize = u64::from(u32::from_le_bytes(entry[28..32].try_into().unwrap()));
            if filesize > 0 && fileoff.checked_add(filesize).is_none_or(|end| end > len) {
                return false;
            }
        }
        at += cmdsize;
    }
    at == commands.len()
}

/// The running process's executable, remembered as it was at start, against what the
/// launcher resolves now.
pub struct ExeWatch {
    path: PathBuf,
    running_mtime: SystemTime,
    running_build: [u8; 32],
    running_executable: bool,
    /// The last change stamp that was hashed and what the hash decided, so a newer file
    /// is read once, not on every tick.
    judged: Mutex<Option<(ChangeStamp, bool)>>,
    /// A recent stamp first seen at this instant: it is judged only after it stayed put.
    observed: Mutex<Option<(ChangeStamp, Instant)>>,
}

impl ExeWatch {
    pub fn for_current_exe() -> io::Result<Self> {
        let path = current_exe_path()?;
        let running_executable = true;
        let running_build = SharedBackendIdentity::current_exe_build_fingerprint()?;
        let running_mtime = SharedBackendIdentity::current_exe_build_mtime()?;
        Ok(Self {
            path,
            running_mtime,
            running_build,
            running_executable,
            judged: Mutex::new(None),
            observed: Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn for_file(path: PathBuf) -> io::Result<Self> {
        let metadata = std::fs::metadata(&path)?;
        let running_mtime = metadata.modified()?;
        let running_executable = true;
        let running_build = hash_file(&path)?;
        Ok(Self {
            path,
            running_mtime,
            running_build,
            running_executable,
            judged: Mutex::new(None),
            observed: Mutex::new(None),
        })
    }

    fn settled(&self, stamp: ChangeStamp) -> bool {
        if SystemTime::now()
            .duration_since(stamp.modified)
            .is_ok_and(|age| age >= REPLACEMENT_SETTLE)
        {
            return true;
        }
        let mut observed = self.observed.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        match *observed {
            Some((seen, since)) if seen == stamp => now.duration_since(since) >= REPLACEMENT_SETTLE,
            _ => {
                *observed = Some((stamp, now));
                false
            }
        }
    }

    fn verified_build(&self, stamp: ChangeStamp) -> Option<[u8; 32]> {
        // gate-exempt: the candidate replacement executable, not a source file
        let mut file = std::fs::File::open(&self.path).ok()?;
        let metadata = file.metadata().ok()?;
        if change_stamp(&metadata)? != stamp {
            return None;
        }
        if self.running_executable
            && (!is_executable(&self.path)
                || !complete_executable_file(&mut file, metadata.len())
                || !executable_ready(&self.path))
        {
            return None;
        }
        let build = crate::broker::name::hash_open_file(&file, metadata.len()).ok()?;
        let after = self.path.metadata().ok().and_then(|meta| change_stamp(&meta))?;
        if after != stamp {
            return None;
        }
        Some(build)
    }

    pub fn superseded(&self) -> bool {
        let Ok(metadata) = std::fs::metadata(&self.path) else { return false };
        let Some(stamp) = change_stamp(&metadata) else { return false };
        if stamp.len == 0 || !exe_supersedes(self.running_mtime, stamp.modified) {
            return false;
        }
        if !self.settled(stamp) {
            return false;
        }
        if self.running_executable && !executable_ready(&self.path) {
            return false;
        }
        let mut judged = self.judged.lock().unwrap_or_else(|p| p.into_inner());
        // Without Unix ctime a same-size rewrite can keep the whole stamp, so only a
        // platform that stamps writes may reuse an earlier verdict.
        let cacheable = cfg!(unix);
        if cacheable {
            if let Some((seen, verdict)) = *judged {
                if seen == stamp {
                    return verdict;
                }
            }
        }
        // A file still being written hashes differently on the next tick; only a read that
        // succeeds is judged.
        let Some(build) = self.verified_build(stamp) else { return false };
        let verdict = build != self.running_build;
        if cacheable {
            *judged = Some((stamp, verdict));
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_strictly_newer_executable_supersedes() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(exe_supersedes(base, base + Duration::from_secs(1)));
        // Control: equal mtimes do not supersede each other, in either direction, and an
        // older executable never supersedes a newer one.
        assert!(!exe_supersedes(base, base));
        assert!(!exe_supersedes(base + Duration::from_secs(1), base));
    }

    fn executable_image(tag: &[u8]) -> Vec<u8> {
        #[cfg(target_os = "linux")]
        {
            let mut image = vec![0u8; 128];
            image[..4].copy_from_slice(b"\x7fELF");
            image[4] = 2;
            image[5] = 1;
            image[6] = 1;
            image[16..18].copy_from_slice(&2u16.to_le_bytes());
            #[cfg(target_arch = "x86_64")]
            image[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
            #[cfg(target_arch = "aarch64")]
            image[18..20].copy_from_slice(&183u16.to_le_bytes());
            image[20..24].copy_from_slice(&1u32.to_le_bytes());
            image[32..40].copy_from_slice(&64u64.to_le_bytes());
            image[52..54].copy_from_slice(&64u16.to_le_bytes());
            image[54..56].copy_from_slice(&56u16.to_le_bytes());
            image[56..58].copy_from_slice(&1u16.to_le_bytes());
            image[64..68].copy_from_slice(&1u32.to_le_bytes());
            image[68..72].copy_from_slice(&5u32.to_le_bytes());
            image[96..104].copy_from_slice(&128u64.to_le_bytes());
            image[104..112].copy_from_slice(&128u64.to_le_bytes());
            let digest = blake3::hash(tag);
            image[120..128].copy_from_slice(&digest.as_bytes()[..8]);
            image
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut image = std::fs::read(std::env::current_exe().unwrap()).unwrap();
            image.extend_from_slice(tag);
            image
        }
    }

    fn write_at(path: &std::path::Path, content: &[u8], secs: u64) {
        if content.is_empty() {
            std::fs::write(path, content).unwrap();
        } else {
            std::fs::write(path, executable_image(content)).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn a_replaced_file_supersedes_only_when_newer_and_different() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        write_at(&exe, b"#!/bin/sh\n#one\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        assert!(!watch.superseded(), "nothing replaced it");
        // Controls: an older file with other content, a newer file with the same content.
        write_at(&exe, b"#!/bin/sh\n#zero\n", 900);
        assert!(!watch.superseded(), "an older build supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#one\n", 2_000);
        assert!(!watch.superseded(), "a touched, unchanged file supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#two\n", 3_000);
        assert!(watch.superseded(), "a newer, different build supersedes");
        write_at(&exe, b"#!/bin/sh\n#two\n", 1_000);
        assert!(!watch.superseded(), "the verdict follows the file, not the last answer");
        write_at(&exe, b"#!/bin/sh\n#one\n", 2_500);
        assert!(!watch.superseded(), "the running build at a newer mtime supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#two\n", 2_500);
        assert!(
            watch.superseded(),
            "a different build under the same newer mtime still supersedes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_executable_replacement_does_not_supersede() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"old", 1_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        std::fs::rename(&exe, dir.path().join("old")).unwrap();
        write_at(&exe, b"partial", 2_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!watch.superseded(), "a file the launcher cannot execute supersedes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn execute_permission_is_checked_for_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"#!/bin/sh\nexit 0\n", 1_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        write_at(&exe, b"#!/bin/sh\nexit 1\n", 2_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!watch.superseded(), "a file without execute permission supersedes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_executable_image_does_not_supersede() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"#!/bin/sh\n#old\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        std::fs::rename(&exe, dir.path().join("old")).unwrap();
        let mut file = std::fs::File::create(&exe).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o755)).unwrap();
        let image = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        file.write_all(&image[..64.min(image.len())]).unwrap();
        drop(file);
        std::thread::sleep(Duration::from_secs(2));
        assert!(!watch.superseded(), "a partial ELF install supersedes nothing");
    }

    #[test]
    fn an_empty_incomplete_replacement_does_not_supersede() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        write_at(&exe, b"#!/bin/sh\n#running\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        write_at(&exe, b"", 2_000);
        assert!(!watch.superseded(), "an empty partial install supersedes nothing");
    }
}
