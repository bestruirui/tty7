use std::path::PathBuf;
use std::sync::OnceLock;

static CONFIG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

pub const PORTABLE_MARKER: &str = ".tty7-portable";

pub const CONFIG_SUBDIR: &str = if cfg!(debug_assertions) {
    ".tty7/dev"
} else {
    ".tty7"
};

pub fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("tty7")
}

pub fn default_config_dir() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(name).filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(CONFIG_SUBDIR))
}

pub fn config_dir_path() -> Option<PathBuf> {
    CONFIG_DIR_OVERRIDE
        .get()
        .cloned()
        .or_else(default_config_dir)
}

pub fn config_path(file: &str) -> Option<PathBuf> {
    Some(config_dir_path()?.join(file))
}

/// Pins an isolated directory for in-process tests.
pub fn set_config_dir(dir: PathBuf) {
    let _ = CONFIG_DIR_OVERRIDE.set(dir);
}

#[cfg(windows)]
pub(crate) fn restrict_to_current_user(
    path: &std::path::Path,
    directory: bool,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_ALL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut bytes = 0;
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut bytes) };
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    };
    let error = std::io::Error::last_os_error();
    unsafe { CloseHandle(token) };
    if result == 0 {
        return Err(error);
    }
    // The aligned buffer owns the SID until the ACL has been built.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let access = EXPLICIT_ACCESS_W {
        grfAccessPermissions: GENERIC_ALL,
        grfAccessMode: SET_ACCESS,
        grfInheritance: if directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            0
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: user.User.Sid.cast(),
        },
    };
    let mut acl = std::ptr::null_mut();
    let result = unsafe { SetEntriesInAclW(1, &access, std::ptr::null(), &mut acl) };
    if result != 0 {
        return Err(std::io::Error::from_raw_os_error(result as i32));
    }
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        )
    };
    unsafe { LocalFree(acl.cast()) };
    if result != 0 {
        return Err(std::io::Error::from_raw_os_error(result as i32));
    }
    Ok(())
}

pub fn prepare_config_dir() -> std::io::Result<PathBuf> {
    let path =
        config_dir_path().ok_or_else(|| std::io::Error::other("user directory is unavailable"))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    restrict_to_current_user(&path, true)?;
    Ok(path)
}

pub fn expand_identity_placeholders(path: &str, host: &str, user: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('h') => out.push_str(host),
            Some('r') => out.push_str(user),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    expand_tilde(&out)
}

/// The platform home directory: `%USERPROFILE%` on Windows, `$HOME` elsewhere.
fn home_dir() -> Option<String> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var(var).ok().filter(|h| !h.is_empty())
}

pub fn expand_tilde_with(path: &str, home: Option<&str>) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home {
            let sep = if home.ends_with('/') { "" } else { "/" };
            return format!("{home}{sep}{rest}");
        }
    } else if path == "~" {
        if let Some(home) = home {
            return home.to_string();
        }
    }
    path.to_string()
}

pub fn expand_tilde(path: &str) -> String {
    expand_tilde_with(path, home_dir().as_deref())
}

/// The private keys publickey auth probes when a connection carries no usable
/// `IdentityFile` of its own — OpenSSH's default-identity behaviour (issue
/// #484). Without it, "no profile key + no agent" offers the server zero keys,
/// which on Windows is the common case (the OpenSSH Authentication Agent
/// service is disabled by default there).
///
/// Both the GUI (`ui::ssh_connect`, preloading cached passphrases) and the
/// daemon (`daemon::ssh::auth`, offering the keys) must see the *same* list:
/// `SshSpec::key_passphrases` is keyed on these exact strings, so the
/// two sides share this one definition rather than formatting their own.
///
/// The list stays short on purpose: every offered key spends one of the
/// server's `MaxAuthTries` (default 6), shared with explicit keys and agent
/// identities. `id_dsa` is long deprecated, `id_xmss`/`id_*_sk` are beyond
/// what russh can sign with, so the three software keys cover what exists in
/// practice — ed25519 first as the modern default.
pub fn default_identity_candidates() -> Vec<String> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    default_identity_candidates_in(&home)
}

/// The pure core, home injected so tests never touch the environment.
pub fn default_identity_candidates_in(home: &str) -> Vec<String> {
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .map(|name| expand_tilde_with(&format!("~/.ssh/{name}"), Some(home)))
        .collect()
}
