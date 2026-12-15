//! SFTP for the SSH server: `sftp`, `scp` (which uses SFTP) and Claude's
//! remote sessions, which upload through it.
//!
//! Windows paths look the way Microsoft's OpenSSH shows them: `/C:/Users/me`,
//! with `/` listing the drives. Relative paths start in the home folder.

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, Status, StatusCode, Version,
};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Component, Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const MAX_READ: u32 = 256 << 10;

enum Open {
    File(tokio::fs::File),
    Dir { entries: Vec<File>, sent: bool },
}

pub struct Sftp {
    home: PathBuf,
    open: HashMap<Vec<u8>, Open>,
    next: u64,
}

impl Sftp {
    pub fn new(home: PathBuf) -> Sftp {
        Sftp { home, open: HashMap::new(), next: 1 }
    }

    fn add(&mut self, o: Open) -> SftpHandle {
        let h = format!("h{}", self.next).into_bytes();
        self.next += 1;
        self.open.insert(h.clone(), o);
        h.into()
    }

    fn file(&mut self, handle: &[u8]) -> Result<&mut tokio::fs::File, StatusCode> {
        match self.open.get_mut(handle) {
            Some(Open::File(f)) => Ok(f),
            _ => Err(StatusCode::Failure),
        }
    }

    /// A client path as a local one; `None` is the list of drives on Windows.
    fn local(&self, p: &str) -> Option<PathBuf> {
        local_path(&self.home, p)
    }
}

fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() }
}

fn io_status(e: std::io::Error) -> StatusCode {
    match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

/// Drop `.` and `..` without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir | Component::Prefix(_)) | None) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(windows)]
fn is_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/')
}

#[cfg(windows)]
fn local_path(home: &Path, p: &str) -> Option<PathBuf> {
    let p = p.replace('\\', "/");
    if p == "/" {
        return None;
    }
    let rest = p.strip_prefix('/').unwrap_or(&p);
    if is_drive(rest) {
        let mut s = rest.to_string();
        if s.len() == 2 {
            s.push('/');
        }
        return Some(normalize(Path::new(&s)));
    }
    if p.starts_with('/') {
        // No drive: the home folder's.
        let drive: PathBuf = home.components().take(2).collect();
        return Some(normalize(&drive.join(rest)));
    }
    if p == "~" || p.starts_with("~/") {
        return Some(normalize(&home.join(p[1..].trim_start_matches('/'))));
    }
    Some(normalize(&home.join(&p)))
}

#[cfg(windows)]
fn remote_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).to_string();
    if is_drive(&s) {
        let s = if s.len() == 2 { format!("{s}/") } else { s };
        return format!("/{s}");
    }
    s
}

#[cfg(not(windows))]
fn local_path(home: &Path, p: &str) -> Option<PathBuf> {
    if p == "~" || p.starts_with("~/") {
        return Some(normalize(&home.join(p[1..].trim_start_matches('/'))));
    }
    Some(normalize(&home.join(p)))
}

#[cfg(not(windows))]
fn remote_path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The drives, as the entries of `/`.
#[cfg(windows)]
fn drives() -> Vec<File> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| File::new(format!("{}:", (b'A' + i) as char), FileAttributes::dummy()))
        .collect()
}

#[cfg(not(windows))]
fn drives() -> Vec<File> {
    Vec::new()
}

fn attrs_of(meta: &std::fs::Metadata) -> FileAttributes {
    FileAttributes::from(meta)
}

async fn apply_attrs(path: &Path, file: Option<&tokio::fs::File>, attrs: &FileAttributes) -> Result<(), StatusCode> {
    if let Some(size) = attrs.size {
        match file {
            Some(f) => f.set_len(size).await.map_err(io_status)?,
            None => {
                let f = tokio::fs::OpenOptions::new().write(true).open(path).await.map_err(io_status)?;
                f.set_len(size).await.map_err(io_status)?;
            }
        }
    }
    if let Some(mode) = attrs.permissions {
        let mut perms = tokio::fs::metadata(path).await.map_err(io_status)?.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(mode & 0o7777);
        }
        #[cfg(not(unix))]
        perms.set_readonly(mode & 0o222 == 0);
        tokio::fs::set_permissions(path, perms).await.map_err(io_status)?;
    }
    if attrs.atime.is_some() || attrs.mtime.is_some() {
        let path = path.to_path_buf();
        let (atime, mtime) = (attrs.atime, attrs.mtime);
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let at = |s: u32| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s as u64);
            let mut times = std::fs::FileTimes::new();
            if let Some(a) = atime {
                times = times.set_accessed(at(a));
            }
            if let Some(m) = mtime {
                times = times.set_modified(at(m));
            }
            std::fs::OpenOptions::new().write(true).open(&path)?.set_times(times)
        })
        .await
        .map_err(|_| StatusCode::Failure)?
        .map_err(io_status)?;
    }
    Ok(())
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _extensions: HashMap<String, String>) -> Result<Version, Self::Error> {
        let mut v = Version::new();
        v.extensions.insert("posix-rename@openssh.com".into(), "1".into());
        v.extensions.insert("fsync@openssh.com".into(), "1".into());
        Ok(v)
    }

    async fn open(&mut self, id: u32, filename: String, pflags: OpenFlags, attrs: FileAttributes) -> Result<Handle, Self::Error> {
        let path = self.local(&filename).ok_or(StatusCode::PermissionDenied)?;
        let opts: std::fs::OpenOptions = pflags.into();
        #[allow(unused_mut)]
        let mut opts = tokio::fs::OpenOptions::from(opts);
        #[cfg(unix)]
        if let Some(mode) = attrs.permissions {
            opts.mode(mode & 0o7777);
        }
        let _ = &attrs;
        let f = opts.open(&path).await.map_err(io_status)?;
        Ok(Handle { id, handle: self.add(Open::File(f)) })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        match self.open.remove(handle.as_bytes()) {
            Some(Open::File(mut f)) => {
                f.flush().await.map_err(io_status)?;
                Ok(ok(id))
            }
            Some(Open::Dir { .. }) => Ok(ok(id)),
            None => Err(StatusCode::Failure),
        }
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let f = self.file(handle.as_bytes())?;
        f.seek(SeekFrom::Start(offset)).await.map_err(io_status)?;
        let mut buf = vec![0u8; len.min(MAX_READ) as usize];
        let mut n = 0;
        while n < buf.len() {
            let r = f.read(&mut buf[n..]).await.map_err(io_status)?;
            if r == 0 {
                break;
            }
            n += r;
        }
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(&mut self, id: u32, handle: SftpHandle, offset: u64, data: Vec<u8>) -> Result<Status, Self::Error> {
        let f = self.file(handle.as_bytes())?;
        f.seek(SeekFrom::Start(offset)).await.map_err(io_status)?;
        f.write_all(&data).await.map_err(io_status)?;
        Ok(ok(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let Some(p) = self.local(&path) else { return Ok(Attrs { id, attrs: FileAttributes::dummy() }) };
        let m = tokio::fs::symlink_metadata(&p).await.map_err(io_status)?;
        Ok(Attrs { id, attrs: attrs_of(&m) })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let Some(p) = self.local(&path) else { return Ok(Attrs { id, attrs: FileAttributes::dummy() }) };
        let m = tokio::fs::metadata(&p).await.map_err(io_status)?;
        Ok(Attrs { id, attrs: attrs_of(&m) })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let f = self.file(handle.as_bytes())?;
        let m = f.metadata().await.map_err(io_status)?;
        Ok(Attrs { id, attrs: attrs_of(&m) })
    }

    async fn setstat(&mut self, id: u32, path: String, attrs: FileAttributes) -> Result<Status, Self::Error> {
        let p = self.local(&path).ok_or(StatusCode::PermissionDenied)?;
        apply_attrs(&p, None, &attrs).await?;
        Ok(ok(id))
    }

    async fn fsetstat(&mut self, id: u32, handle: SftpHandle, attrs: FileAttributes) -> Result<Status, Self::Error> {
        // Only the size goes through the handle; the rest needs the path, which
        // a handle doesn't keep. Clients set times with setstat after closing.
        let f = self.file(handle.as_bytes())?;
        if let Some(size) = attrs.size {
            f.set_len(size).await.map_err(io_status)?;
        }
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let entries = match self.local(&path) {
            None => drives(),
            Some(p) => {
                let mut rd = tokio::fs::read_dir(&p).await.map_err(io_status)?;
                let mut entries = Vec::new();
                while let Some(e) = rd.next_entry().await.map_err(io_status)? {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let attrs = match e.metadata().await {
                        Ok(m) => attrs_of(&m),
                        Err(_) => FileAttributes::empty(),
                    };
                    entries.push(File::new(name, attrs));
                }
                entries
            }
        };
        Ok(Handle { id, handle: self.add(Open::Dir { entries, sent: false }) })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        match self.open.get_mut(handle.as_bytes()) {
            Some(Open::Dir { entries, sent }) => {
                if *sent || entries.is_empty() {
                    return Err(StatusCode::Eof);
                }
                // A few hundred per reply keeps each packet small.
                let n = entries.len().min(200);
                let files: Vec<File> = entries.drain(..n).collect();
                if entries.is_empty() {
                    *sent = true;
                }
                Ok(Name { id, files })
            }
            _ => Err(StatusCode::Failure),
        }
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        let p = self.local(&filename).ok_or(StatusCode::PermissionDenied)?;
        tokio::fs::remove_file(&p).await.map_err(io_status)?;
        Ok(ok(id))
    }

    async fn mkdir(&mut self, id: u32, path: String, _attrs: FileAttributes) -> Result<Status, Self::Error> {
        let p = self.local(&path).ok_or(StatusCode::PermissionDenied)?;
        tokio::fs::create_dir(&p).await.map_err(io_status)?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        let p = self.local(&path).ok_or(StatusCode::PermissionDenied)?;
        tokio::fs::remove_dir(&p).await.map_err(io_status)?;
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let name = match self.local(&path) {
            None => "/".to_string(),
            Some(p) => remote_path(&p),
        };
        Ok(Name { id, files: vec![File::dummy(name)] })
    }

    async fn rename(&mut self, id: u32, oldpath: String, newpath: String) -> Result<Status, Self::Error> {
        let from = self.local(&oldpath).ok_or(StatusCode::PermissionDenied)?;
        let to = self.local(&newpath).ok_or(StatusCode::PermissionDenied)?;
        // SFTP's own rename never replaces a file; posix-rename does.
        if tokio::fs::symlink_metadata(&to).await.is_ok() {
            return Err(StatusCode::Failure);
        }
        tokio::fs::rename(&from, &to).await.map_err(io_status)?;
        Ok(ok(id))
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let p = self.local(&path).ok_or(StatusCode::PermissionDenied)?;
        let target = tokio::fs::read_link(&p).await.map_err(io_status)?;
        Ok(Name { id, files: vec![File::dummy(remote_path(&target))] })
    }

    async fn symlink(&mut self, id: u32, linkpath: String, targetpath: String) -> Result<Status, Self::Error> {
        #[cfg(unix)]
        {
            let link = self.local(&linkpath).ok_or(StatusCode::PermissionDenied)?;
            tokio::fs::symlink(&targetpath, &link).await.map_err(io_status)?;
            Ok(ok(id))
        }
        #[cfg(not(unix))]
        {
            let _ = (id, linkpath, targetpath);
            Err(StatusCode::OpUnsupported)
        }
    }

    async fn extended(&mut self, id: u32, request: String, data: Vec<u8>) -> Result<Packet, Self::Error> {
        match request.as_str() {
            "posix-rename@openssh.com" => {
                let mut r = Reader(&data);
                let (from, to) = (r.string()?, r.string()?);
                let from = self.local(&from).ok_or(StatusCode::PermissionDenied)?;
                let to = self.local(&to).ok_or(StatusCode::PermissionDenied)?;
                tokio::fs::rename(&from, &to).await.map_err(io_status)?;
                Ok(Packet::Status(ok(id)))
            }
            "fsync@openssh.com" => {
                let mut r = Reader(&data);
                let handle = r.bytes()?;
                let f = self.file(&handle)?;
                f.flush().await.map_err(io_status)?;
                f.sync_all().await.map_err(io_status)?;
                Ok(Packet::Status(ok(id)))
            }
            _ => Err(StatusCode::OpUnsupported),
        }
    }
}

/// SSH strings (u32 length + bytes) out of an extended request.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes(&mut self) -> Result<Vec<u8>, StatusCode> {
        if self.0.len() < 4 {
            return Err(StatusCode::BadMessage);
        }
        let n = u32::from_be_bytes(self.0[..4].try_into().unwrap()) as usize;
        if self.0.len() < 4 + n {
            return Err(StatusCode::BadMessage);
        }
        let b = self.0[4..4 + n].to_vec();
        self.0 = &self.0[4 + n..];
        Ok(b)
    }

    fn string(&mut self) -> Result<String, StatusCode> {
        Ok(String::from_utf8_lossy(&self.bytes()?).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn unix_paths() {
        let home = Path::new("/home/me");
        assert_eq!(local_path(home, ".").unwrap(), PathBuf::from("/home/me"));
        assert_eq!(local_path(home, "a/../b").unwrap(), PathBuf::from("/home/me/b"));
        assert_eq!(local_path(home, "/etc/hosts").unwrap(), PathBuf::from("/etc/hosts"));
        assert_eq!(local_path(home, "~/x").unwrap(), PathBuf::from("/home/me/x"));
        assert_eq!(local_path(home, "/../..").unwrap(), PathBuf::from("/"));
        assert_eq!(remote_path(Path::new("/home/me")), "/home/me");
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        let home = Path::new(r"C:\Users\me");
        assert_eq!(local_path(home, "/"), None);
        assert_eq!(local_path(home, ".").unwrap(), PathBuf::from(r"C:\Users\me"));
        assert_eq!(local_path(home, "/C:/Windows").unwrap(), PathBuf::from(r"C:\Windows"));
        assert_eq!(local_path(home, "/D:").unwrap(), PathBuf::from(r"D:\"));
        assert_eq!(local_path(home, r"C:\x\..\y").unwrap(), PathBuf::from(r"C:\y"));
        assert_eq!(local_path(home, ".claude/remote").unwrap(), PathBuf::from(r"C:\Users\me\.claude\remote"));
        assert_eq!(local_path(home, "/Temp").unwrap(), PathBuf::from(r"C:\Temp"));
        assert_eq!(remote_path(Path::new(r"C:\Users\me")), "/C:/Users/me");
        assert_eq!(remote_path(Path::new(r"C:\")), "/C:/");
    }
}
