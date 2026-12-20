//! Settings authority comes from a native folder selection, never from an IPC path.
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(windows)]
#[path = "settings_root_windows.rs"]
mod windows;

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
        #[cfg(not(windows))]
        let mut file = {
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
            self.dir.open_with(&name, &options)?
        };
        #[cfg(windows)]
        let mut file = windows::create(&self.dir, &name)?;
        let result = (|| {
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
            #[cfg(not(windows))]
            self.dir.rename(&name, &self.dir, ".env")?;
            #[cfg(windows)]
            windows::publish(&file, &self.dir)?;
            #[cfg(unix)]
            self.dir.try_clone()?.into_std_file().sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            #[cfg(not(windows))]
            let _ = self.dir.remove_file(&name);
            #[cfg(windows)]
            let _ = windows::discard(&file);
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

/// End native authority for a directory tree. In-flight operations keep their own capability
/// until they finish; subsequent requests must obtain fresh native consent.
pub fn revoke_native_under(root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    SELECTED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .retain(|path, _| !path.starts_with(&root));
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
        drop(repeated);
        drop(root);
        crate::test_support::remove_settings_root(path).unwrap();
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
            revoke_native_under(&path);
            // The local capability is released below before cleanup.
        } else {
            // Windows can prevent the directory rename while the selected handle is retained.
            assert_eq!(
                std::fs::read_to_string(path.join(".env")).unwrap(),
                "SYNTHETIC=original\n"
            );
            assert!(require(&path).is_ok());
        }
        drop(root);
        if moved.exists() {
            crate::test_support::remove_settings_root(moved).unwrap();
        }
        crate::test_support::remove_settings_root(path).unwrap();
    }

    #[test]
    fn a_persisted_path_never_restores_consent_after_process_handles_are_lost() {
        let path = fixture("settings-restart");
        let moved = path.with_extension("old");
        let selected = SettingsRoot::select_native(&path).unwrap();
        std::fs::write(path.join(".env"), "SYNTHETIC=previous\n").unwrap();
        revoke_native_under(&path);
        drop(selected);
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(".env"), "SYNTHETIC=substituted\n").unwrap();
        assert!(require(&path).is_err());
        assert!(read(&path.join(".env")).is_err());
        // Only a new explicit native selection can adopt the replacement.
        SettingsRoot::select_native(&path).unwrap();
        assert_eq!(read(&path.join(".env")).unwrap(), "SYNTHETIC=substituted\n");
        crate::test_support::remove_settings_root(path).unwrap();
        crate::test_support::remove_settings_root(moved).unwrap();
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
        drop(root);
        crate::test_support::remove_settings_root(path).unwrap();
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
        drop(root);
        crate::test_support::remove_settings_root(path).unwrap();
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
        drop(root);
        crate::test_support::remove_settings_root(path).unwrap();
    }

    #[cfg(windows)]
    fn assert_windows_private_acl(file: &impl std::os::windows::io::AsRawHandle) {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, LocalFree},
            Security::{Authorization::*, *},
            System::Threading::*,
        };
        unsafe {
            let mut descriptor = std::ptr::null_mut();
            let mut dacl = std::ptr::null_mut();
            assert_eq!(
                GetSecurityInfo(
                    file.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut dacl,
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
                    &mut length
                ),
                0
            );
            assert!(length > 0);
            let sddl = String::from_utf16(std::slice::from_raw_parts(text, (length - 1) as usize))
                .unwrap();
            LocalFree(text.cast());
            let mut control = 0;
            let mut revision = 0;
            assert_ne!(
                GetSecurityDescriptorControl(descriptor, &mut control, &mut revision),
                0
            );
            assert_ne!(control & SE_DACL_PROTECTED, 0, "{sddl}");
            assert!(!dacl.is_null(), "{sddl}");
            assert_eq!(
                (*dacl).AceCount,
                1,
                "only one principal may receive access: {sddl}"
            );
            let mut raw_ace = std::ptr::null_mut();
            assert_ne!(GetAce(dacl, 0, &mut raw_ace), 0);
            let ace = &*raw_ace.cast::<ACCESS_ALLOWED_ACE>();
            // ACCESS_ALLOWED_ACE_TYPE is zero in the Windows ACE_HEADER contract.
            assert_eq!(ace.Header.AceType, 0, "{sddl}");
            assert_eq!(u32::from(ace.Header.AceFlags) & INHERITED_ACE, 0, "{sddl}");
            assert_eq!(
                ace.Mask,
                windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS,
                "{sddl}"
            );
            let mut token = std::ptr::null_mut();
            assert_ne!(
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token),
                0
            );
            let mut needed = 0;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let mut buffer = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            );
            CloseHandle(token);
            assert_ne!(ok, 0);
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let trustee = std::ptr::addr_of!(ace.SidStart).cast_mut().cast();
            assert_ne!(
                EqualSid(user.User.Sid, trustee),
                0,
                "the ACE must name the current user: {sddl}"
            );
            LocalFree(descriptor);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_selection_and_private_acl() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{Authorization::*, *},
            Storage::FileSystem::*,
        };
        let target = fixture("settings-ntfs-target");
        let other = fixture("settings-ntfs-other");
        // Give this synthetic directory an inheritable Everyone/full-control ACL. A staging
        // file that merely inherits permissions would be exposed before a later ACL update.
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .access_mode(WRITE_DAC | READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&target)
            .unwrap();
        unsafe {
            let sddl: Vec<u16> = "D:P(A;OICI;FA;;;WD)"
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let mut descriptor = std::ptr::null_mut();
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut()
                ),
                0
            );
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl = std::ptr::null_mut();
            assert_ne!(
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted),
                0
            );
            assert_ne!(present, 0);
            assert_eq!(
                SetSecurityInfo(
                    directory.as_raw_handle(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null_mut()
                ),
                0
            );
            LocalFree(descriptor);
        }
        drop(directory);
        let alias = target.with_extension("junction");
        junction::create(&target, &alias).unwrap();
        let root = SettingsRoot::select_native(&alias).unwrap();
        root.update(|_| Ok(b"SYNTHETIC=private\n".to_vec()))
            .unwrap();
        assert_eq!(read(&target.join(".env")).unwrap(), "SYNTHETIC=private\n");
        let staged_name = ".openbot-settings-acl-fixture.tmp";
        let staged = windows::create(&root.dir, staged_name).unwrap();
        assert_eq!(staged.metadata().unwrap().len(), 0);
        assert_windows_private_acl(&staged);
        assert!(
            std::fs::File::open(target.join(staged_name)).is_err(),
            "staging must remain exclusively held"
        );
        assert!(
            std::fs::rename(target.join(staged_name), target.join("redirected.tmp")).is_err(),
            "the staging entry must not be redirectable before publication"
        );
        windows::discard(&staged).unwrap();
        drop(staged);
        assert!(!root.dir.exists(staged_name));
        let file = std::fs::File::open(target.join(".env")).unwrap();
        assert_windows_private_acl(&file);
        drop(file);
        junction::delete(&alias).unwrap();
        // The junction crate removes the reparse point, leaving its empty directory behind.
        std::fs::remove_dir(&alias).unwrap();
        junction::create(&other, &alias).unwrap();
        assert!(require(&target).is_err());
        assert!(root.update(|_| Ok(b"wrong".to_vec())).is_err());
        drop(root);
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
        std::fs::remove_dir(target.with_extension("junction")).unwrap();
        drop(root);
        crate::test_support::remove_settings_root(target).unwrap();
        crate::test_support::remove_settings_root(other).unwrap();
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
        drop(root);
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
        drop(root);
        crate::test_support::remove_settings_root(target).unwrap();
        crate::test_support::remove_settings_root(other).unwrap();
    }
}
