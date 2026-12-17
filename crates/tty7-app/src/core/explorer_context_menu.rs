#![cfg(windows)]

//! Optional Windows Explorer context-menu integration.

use anyhow::{Context as _, Result};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt as _;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::core::HRESULT;
use windows_registry::{CURRENT_USER, HSTRING, Key};
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

#[derive(Clone, Copy)]
enum Location {
    Directory,
    Background,
}

impl Location {
    fn key(self) -> &'static str {
        match self {
            Self::Directory => r"Software\Classes\Directory\shell\tty7",
            Self::Background => r"Software\Classes\Directory\Background\shell\tty7",
        }
    }

    fn label(self) -> &'static str {
        crate::ui::i18n::t(match self {
            Self::Directory => crate::ui::i18n::L10nKey::ExplorerMenuOpenIn,
            Self::Background => crate::ui::i18n::L10nKey::ExplorerMenuOpenHere,
        })
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Directory => "%1",
            Self::Background => "%V",
        }
    }
}

fn set_string(key: &Key, name: &str, value: &OsStr) -> Result<()> {
    let wide = value.encode_wide().collect::<Vec<_>>();
    key.set_hstring(name, &HSTRING::from_wide(&wide))
        .context("writing a tty7 Explorer registry value")
}

fn is_missing(code: i32) -> bool {
    [
        HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0).0,
        HRESULT::from_win32(ERROR_PATH_NOT_FOUND.0).0,
    ]
    .contains(&code)
}

fn delete_tree(path: &str) -> Result<()> {
    match CURRENT_USER.remove_tree(path) {
        Ok(()) => Ok(()),
        Err(error) if is_missing(error.code().0) => Ok(()),
        Err(error) => Err(error).context("removing the tty7 Explorer registry key"),
    }
}

fn key_exists(path: &str) -> Result<bool> {
    match CURRENT_USER.open(path) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(error.code().0) => Ok(false),
        Err(error) => Err(error).context("opening a tty7 Explorer registry key"),
    }
}

fn notify_explorer() {
    // SAFETY: SHCNE_ASSOCCHANGED with SHCNF_IDLIST carries no item pointers.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

pub fn register() -> Result<()> {
    let app = std::env::current_exe().context("locating the running tty7 application")?;
    for location in [Location::Directory, Location::Background] {
        delete_tree(location.key())?;
        let root = CURRENT_USER
            .create(location.key())
            .context("creating the tty7 Explorer registry key")?;
        set_string(&root, "", OsStr::new(location.label()))?;
        set_string(&root, "Icon", app.as_os_str())?;

        let mut command = OsString::from("\"");
        command.push(app.as_os_str());
        command.push("\" --open-path \"");
        command.push(location.placeholder());
        command.push("\"");
        let command_key = CURRENT_USER
            .create(format!(r"{}\command", location.key()))
            .context("creating the tty7 Explorer command key")?;
        set_string(&command_key, "", &command)?;
    }
    notify_explorer();
    Ok(())
}

pub fn unregister() -> Result<()> {
    let registered =
        key_exists(Location::Directory.key())? || key_exists(Location::Background.key())?;
    let directory = delete_tree(Location::Directory.key());
    let background = delete_tree(Location::Background.key());
    directory?;
    background?;
    if registered {
        notify_explorer();
    }
    Ok(())
}

pub fn refresh_labels() {
    let result = (|| {
        let mut restated = false;
        for location in [Location::Directory, Location::Background] {
            let key = match CURRENT_USER.open(location.key()) {
                Ok(key) => key,
                Err(error) if is_missing(error.code().0) => continue,
                Err(error) => {
                    return Err(error).context("opening a tty7 Explorer registry key");
                }
            };
            set_string(&key, "", OsStr::new(location.label()))?;
            restated = true;
        }
        if restated {
            notify_explorer();
        }
        Ok(())
    })();
    if let Err(error) = result {
        log::warn!("could not restate the Explorer context-menu labels: {error}");
    }
}
