//! Settings authority comes from a native folder selection, never from an IPC path.
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

static SELECTED: OnceLock<Mutex<BTreeMap<PathBuf, Arc<SettingsRoot>>>> = OnceLock::new();

pub struct SettingsRoot {
    dir: Dir,
    selected: PathBuf,
    target: PathBuf,
    identity: same_file::Handle,
    update: Arc<Mutex<()>>,
}

fn recovery() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied,
        "Select the installation folder again using Choose folder. Its identity could not be verified.")
}

impl SettingsRoot {
    /// Call only with a path returned by the native folder dialog.
    pub fn select_native(path: &Path) -> io::Result<Arc<Self>> {
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        #[cfg(windows)]
        require_ntfs(&dir)?;
        let identity = same_file::Handle::from_file(dir.try_clone()?.into_std_file())?;
        let target = std::fs::canonicalize(path)?;
        let mut selected = SELECTED.get_or_init(Default::default).lock().unwrap();
        // A repeated native selection must not create a second writer lock for the same target.
        let update = selected
            .get(&target)
            .filter(|previous| previous.identity == identity)
            .map(|previous| previous.update.clone())
            .unwrap_or_default();
        let root = Arc::new(Self {
            dir,
            selected: path.to_path_buf(),
            target,
            identity,
            update,
        });
        root.verify()?;
        selected.insert(root.target.clone(), root.clone());
        Ok(root)
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    fn verify(&self) -> io::Result<()> {
        for path in [&self.selected, &self.target] {
            if same_file::Handle::from_path(path).map_err(|_| recovery())? != self.identity {
                return Err(recovery());
            }
        }
        Ok(())
    }

    fn read(&self) -> io::Result<String> {
        self.read_snapshot().map(|snapshot| snapshot.0)
    }

    fn read_snapshot(&self) -> io::Result<(String, Option<same_file::Handle>)> {
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = match self.dir.open_with(".env", &options) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((String::new(), None)),
            Err(e) => return Err(e),
        };
        let metadata = file.metadata()?;
        use cap_fs_ext::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(recovery());
        }
        if !metadata.is_file() {
            return Err(recovery());
        }
        let mut text = String::new();
        (&file).read_to_string(&mut text)?;
        let identity = same_file::Handle::from_file(file.into_std())?;
        Ok((text, Some(identity)))
    }

    /// One retained directory handle covers reading, private staging and publication.
    pub fn update(&self, compose: impl FnOnce(String) -> io::Result<Vec<u8>>) -> io::Result<()> {
        let _lock = self.update.lock().unwrap();
        self.verify()?;
        let (existing, identity) = self.read_snapshot()?;
        let bytes = compose(existing.clone())?;
        let name = format!(".openbot-settings-{:016x}.tmp", rand::random::<u64>());
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt;
            use windows_sys::Win32::{Foundation::GENERIC_WRITE, Storage::FileSystem::WRITE_DAC};
            // SetSecurityInfo needs WRITE_DAC on this exact newly-created handle.
            options.access_mode(GENERIC_WRITE | WRITE_DAC);
        }
        // Only clean up a name we successfully created.
        let mut file = self.dir.open_with(&name, &options)?;
        let result = (|| {
            #[cfg(windows)]
            make_private(&file)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            self.verify()?;
            // Recheck links before replacement. The rename itself never follows the destination.
            let (current, current_identity) = self.read_snapshot()?;
            if current != existing || current_identity != identity {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Settings changed during the update. Review the existing file and retry.",
                ));
            }
            self.dir.rename(&name, &self.dir, ".env")?;
            #[cfg(unix)]
            self.dir.try_clone()?.into_std_file().sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.dir.remove_file(&name);
        }
        result
    }
}

#[cfg(windows)]
fn require_ntfs(dir: &Dir) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut filesystem = [0u16; 64];
    // SAFETY: the Dir owns a live handle; the output buffer and its length agree.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = filesystem
        .iter()
        .position(|c| *c == 0)
        .ok_or_else(recovery)?;
    if String::from_utf16_lossy(&filesystem[..end]) != "NTFS" {
        return Err(io::Error::new(io::ErrorKind::Unsupported,
            "Secure settings require an NTFS installation folder on Windows. Choose an NTFS folder and select it again."));
    }
    Ok(())
}

#[cfg(windows)]
fn make_private(file: &cap_std::fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        System::Threading::*,
    };
    // Restrict the newly-created empty file before any setting bytes are written. Inheriting a
    // shared installation folder's ACL would otherwise publish credentials through the staging file.
    // SAFETY: successful token queries initialize the aligned buffer below. TOKEN_USER and
    // its SID remain in that buffer through SetEntriesInAclW. The ACL returned by Windows
    // stays live through SetSecurityInfo and is released exactly once with LocalFree.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut needed = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed < std::mem::size_of::<TOKEN_USER>() as u32 || needed > 4096 {
            CloseHandle(token);
            return Err(recovery());
        }
        let mut buffer = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(error);
        }
        let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: 0,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: user.User.Sid.cast(),
            },
        };
        let mut dacl = std::ptr::null_mut();
        let status = SetEntriesInAclW(1, &entry, std::ptr::null(), &mut dacl);
        if status != 0 || dacl.is_null() {
            if !dacl.is_null() {
                LocalFree(dacl.cast());
            }
            return Err(if status == 0 {
                recovery()
            } else {
                io::Error::from_raw_os_error(status as i32)
            });
        }
        let status = SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        );
        LocalFree(dacl.cast());
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}

pub fn require(root: &Path) -> io::Result<Arc<SettingsRoot>> {
    let selected = SELECTED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(root)
        .cloned()
        .ok_or_else(recovery)?;
    selected.verify()?;
    Ok(selected)
}

pub fn read(path: &Path) -> io::Result<String> {
    let root = require(path.parent().ok_or_else(recovery)?)?;
    let _lock = root.update.lock().unwrap();
    root.read()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(label: &str) -> PathBuf {
        let path = crate::test_support::temp_root(label);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn renderer_path_is_not_consent_and_normal_updates_are_private() {
        let path = fixture("settings-consent");
        assert!(require(&path).is_err());
        let root = SettingsRoot::select_native(&path).unwrap();
        let repeated = SettingsRoot::select_native(&path).unwrap();
        let held = root.update.lock().unwrap();
        assert!(
            repeated.update.try_lock().is_err(),
            "reselection must share the existing writer lock"
        );
        drop(held);
        root.update(|_| Ok(b"SYNTHETIC=old\n".to_vec())).unwrap();
        root.update(|old| Ok(format!("{old}OTHER=value\n").into_bytes()))
            .unwrap();
        assert_eq!(
            read(&path.join(".env")).unwrap(),
            "SYNTHETIC=old\nOTHER=value\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(path.join(".env")).unwrap().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn directory_substitution_during_update_fails_without_writing_either_target() {
        let path = fixture("settings-substitution");
        let moved = path.with_extension("moved");
        let root = SettingsRoot::select_native(&path).unwrap();
        std::fs::write(path.join(".env"), "SYNTHETIC=original\n").unwrap();
        let result = root.update(|_| {
            std::fs::rename(&path, &moved)?;
            std::fs::create_dir(&path)?;
            std::fs::write(path.join(".env"), "SYNTHETIC=replacement\n")?;
            Ok(b"SYNTHETIC=updated\n".to_vec())
        });
        assert!(result.is_err());
        if moved.exists() {
            assert_eq!(
                std::fs::read_to_string(moved.join(".env")).unwrap(),
                "SYNTHETIC=original\n"
            );
            assert_eq!(
                std::fs::read_to_string(path.join(".env")).unwrap(),
                "SYNTHETIC=replacement\n"
            );
            assert!(require(&path).is_err());
            std::fs::remove_dir_all(moved).unwrap();
        } else {
            // Windows can prevent the directory rename while the selected handle is retained.
            assert_eq!(
                std::fs::read_to_string(path.join(".env")).unwrap(),
                "SYNTHETIC=original\n"
            );
            assert!(require(&path).is_ok());
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_persisted_path_never_restores_consent_after_process_handles_are_lost() {
        let path = fixture("settings-restart");
        let moved = path.with_extension("old");
        let selected = SettingsRoot::select_native(&path).unwrap();
        std::fs::write(path.join(".env"), "SYNTHETIC=previous\n").unwrap();
        SELECTED.get().unwrap().lock().unwrap().remove(&path);
        drop(selected);
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(".env"), "SYNTHETIC=substituted\n").unwrap();
        assert!(require(&path).is_err());
        assert!(read(&path.join(".env")).is_err());
        // Only a new explicit native selection can adopt the replacement.
        SettingsRoot::select_native(&path).unwrap();
        assert_eq!(read(&path.join(".env")).unwrap(), "SYNTHETIC=substituted\n");
        std::fs::remove_dir_all(path).unwrap();
        std::fs::remove_dir_all(moved).unwrap();
    }

    #[test]
    fn failed_composition_keeps_existing_settings_and_leaves_no_staging_file() {
        let path = fixture("settings-compose-error");
        let root = SettingsRoot::select_native(&path).unwrap();
        root.update(|_| Ok(b"SYNTHETIC=kept\n".to_vec())).unwrap();
        assert!(root
            .update(|_| Err(io::Error::other("synthetic refusal")))
            .is_err());
        assert_eq!(root.read().unwrap(), "SYNTHETIC=kept\n");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn replacing_settings_during_composition_preserves_the_replacement() {
        let path = fixture("settings-file-substitution");
        let root = SettingsRoot::select_native(&path).unwrap();
        root.update(|_| Ok(b"SYNTHETIC=original\n".to_vec()))
            .unwrap();
        assert!(root
            .update(|_| {
                std::fs::remove_file(path.join(".env"))?;
                std::fs::write(path.join(".env"), "SYNTHETIC=replacement\n")?;
                Ok(b"SYNTHETIC=must-not-publish\n".to_vec())
            })
            .is_err());
        assert_eq!(root.read().unwrap(), "SYNTHETIC=replacement\n");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directories_dangling_links_and_fifos_are_not_settings() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let path = fixture("settings-nonregular");
        let root = SettingsRoot::select_native(&path).unwrap();
        let env = path.join(".env");
        std::fs::create_dir(&env).unwrap();
        assert!(root.read().is_err());
        std::fs::remove_dir(&env).unwrap();
        symlink(path.join("missing"), &env).unwrap();
        assert!(root.read().is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        std::fs::remove_file(&env).unwrap();
        let name = std::ffi::CString::new(env.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(
            root.read().is_err(),
            "opening a named pipe must not block on a writer"
        );
        std::fs::remove_dir_all(path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_selection_and_private_acl() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{Authorization::*, *},
        };
        let target = fixture("settings-ntfs-target");
        let other = fixture("settings-ntfs-other");
        let alias = target.with_extension("junction");
        junction::create(&target, &alias).unwrap();
        let root = SettingsRoot::select_native(&alias).unwrap();
        root.update(|_| Ok(b"SYNTHETIC=private\n".to_vec()))
            .unwrap();
        assert_eq!(read(&target.join(".env")).unwrap(), "SYNTHETIC=private\n");
        let file = std::fs::File::open(target.join(".env")).unwrap();
        unsafe {
            let mut descriptor = std::ptr::null_mut();
            assert_eq!(
                GetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut descriptor
                ),
                0
            );
            let mut text = std::ptr::null_mut();
            let mut length = 0;
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    std::ptr::null_mut()
                ),
                0
            );
            assert!(length > 0);
            let sddl = String::from_utf16(std::slice::from_raw_parts(text, (length - 1) as usize))
                .unwrap();
            LocalFree(text.cast());
            LocalFree(descriptor);
            assert!(sddl.starts_with("D:P(A;;FA;;;"), "{sddl}");
            assert_eq!(
                sddl.matches('(').count(),
                1,
                "only the current user receives access: {sddl}"
            );
        }
        drop(file);
        junction::delete(&alias).unwrap();
        junction::create(&other, &alias).unwrap();
        assert!(require(&target).is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        let root = SettingsRoot::select_native(&target).unwrap();
        let outside = other.join("synthetic.txt");
        std::fs::write(&outside, "SYNTHETIC=outside\n").unwrap();
        std::fs::remove_file(target.join(".env")).unwrap();
        std::fs::hard_link(&outside, target.join(".env")).unwrap();
        assert!(root.read().is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        std::fs::remove_file(target.join(".env")).unwrap();
        std::os::windows::fs::symlink_file(&outside, target.join(".env")).unwrap();
        assert!(root.read().is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        assert_eq!(
            std::fs::read_to_string(outside).unwrap(),
            "SYNTHETIC=outside\n"
        );
        junction::delete(alias).unwrap();
        std::fs::remove_dir_all(target).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn intentional_linked_root_is_anchored_but_retargeting_and_linked_settings_are_refused() {
        use std::os::unix::fs::symlink;
        let target = fixture("settings-linked-target");
        let other = fixture("settings-linked-other");
        let alias = target.with_extension("alias");
        symlink(&target, &alias).unwrap();
        let root = SettingsRoot::select_native(&alias).unwrap();
        root.update(|_| Ok(b"SYNTHETIC=selected\n".to_vec()))
            .unwrap();
        assert_eq!(read(&target.join(".env")).unwrap(), "SYNTHETIC=selected\n");
        std::fs::remove_file(&alias).unwrap();
        symlink(&other, &alias).unwrap();
        assert!(require(&target).is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        let root = SettingsRoot::select_native(&target).unwrap();
        let outside = other.join("synthetic.txt");
        std::fs::write(&outside, "SYNTHETIC=outside\n").unwrap();
        std::fs::remove_file(target.join(".env")).unwrap();
        symlink(&outside, target.join(".env")).unwrap();
        assert!(root.read().is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        std::fs::remove_file(target.join(".env")).unwrap();
        std::fs::hard_link(&outside, target.join(".env")).unwrap();
        assert!(root.read().is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        assert_eq!(
            std::fs::read_to_string(outside).unwrap(),
            "SYNTHETIC=outside\n"
        );
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_dir_all(target).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }
}
