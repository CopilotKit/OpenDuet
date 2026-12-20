//! NTFS staging: private security at creation, and publication through the same exclusive handle.
use cap_std::fs::{Dir, File};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem::*},
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        },
        System::{Threading::*, IO::IO_STATUS_BLOCK},
    },
};

struct PrivateSecurity {
    descriptor: SECURITY_DESCRIPTOR,
    acl: *mut ACL,
}

impl Drop for PrivateSecurity {
    fn drop(&mut self) {
        // SAFETY: SetEntriesInAclW allocated this ACL with LocalAlloc; it is owned by this guard.
        unsafe {
            LocalFree(self.acl.cast());
        }
    }
}

fn private_security() -> io::Result<PrivateSecurity> {
    // SAFETY: checked token queries initialize an aligned, bounded buffer. Windows copies the
    // token SID into the allocated ACL before the buffer is dropped. The guard owns that ACL.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut needed = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed < std::mem::size_of::<TOKEN_USER>() as u32 || needed > 4096 {
            CloseHandle(token);
            return Err(io::Error::other(
                "Cannot determine the current Windows user.",
            ));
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
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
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
        let mut acl = std::ptr::null_mut();
        let status = SetEntriesInAclW(1, &entry, std::ptr::null(), &mut acl);
        if status != 0 || acl.is_null() {
            if !acl.is_null() {
                LocalFree(acl.cast());
            }
            return Err(io::Error::other(format!(
                "Cannot construct a private Windows ACL: {status}"
            )));
        }
        let mut security = PrivateSecurity {
            descriptor: std::mem::zeroed(),
            acl,
        };
        let descriptor = std::ptr::addr_of_mut!(security.descriptor).cast();
        if InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION) == 0
            || SetSecurityDescriptorDacl(descriptor, 1, acl, 0) == 0
            || SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(security)
    }
}

fn nt_result(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        // SAFETY: converting an NT status does not dereference any application memory.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    }
}

pub(super) fn create(dir: &Dir, name: &str) -> io::Result<File> {
    // This is an internal generated staging name, never a renderer path or an NT stream name.
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid settings staging name.",
        ));
    }
    let mut name: Vec<u16> = name.encode_utf16().collect();
    let length = u16::try_from(name.len() * 2).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Settings staging name is too long.",
        )
    })?;
    let security = private_security()?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: &security.descriptor,
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut handle = std::ptr::null_mut();
    // SAFETY: name/security buffers and the retained directory handle live through this
    // synchronous call. FILE_CREATE is exclusive, the name is one component, and the protected
    // DACL is applied by the kernel at creation, before the file becomes accessible.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            &attributes,
            &mut status,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            0,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    nt_result(result)?;
    // SAFETY: successful NtCreateFile returned a newly owned live file handle. No sharing is
    // granted, so another process cannot open, unlink or redirect this staging object.
    Ok(File::from_std(unsafe {
        std::fs::File::from_raw_handle(handle)
    }))
}

pub(super) fn publish(file: &File, dir: &Dir) -> io::Result<()> {
    let name: Vec<u16> = ".env".encode_utf16().collect();
    let size = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName) + name.len() * 2;
    let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: the aligned allocation covers the header and complete fixed destination name.
    // Both live handles are borrowed for this synchronous operation. Renaming the exclusive
    // source handle avoids reopening a substitutable staging pathname.
    unsafe {
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        // The comparison snapshots keep the old settings inode open. NTFS POSIX replacement
        // preserves those readers while atomically publishing the new object at the same name.
        (*info).Anonymous.Flags = FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS;
        (*info).RootDirectory = dir.as_raw_handle();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast(),
            name.len(),
        );
        nt_result(NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            info.cast(),
            size as u32,
            FileRenameInformationEx,
        ))
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Publishing private settings failed: {error}"),
            )
        })
    }
}

pub(super) fn discard(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: this marks only our exclusively held staging object for deletion at close.
    unsafe {
        nt_result(NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            std::ptr::addr_of!(info).cast(),
            std::mem::size_of_val(&info) as u32,
            FileDispositionInformation,
        ))
    }
}
