//! Receives Windows notification clicks through the registered COM activator.
//! The toast's `launch` argument identifies the terminal pane by its UUID.

use windows::Win32::Foundation::{BOOL, CLASS_E_NOAGGREGATION, E_POINTER};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoInitializeEx, CoRegisterClassObject,
    IClassFactory, IClassFactory_Impl, REGCLS_MULTIPLEUSE,
};
use windows::Win32::UI::Notifications::{
    INotificationActivationCallback, INotificationActivationCallback_Impl,
    NOTIFICATION_USER_INPUT_DATA,
};
use windows::core::{GUID, IUnknown, Interface, PCWSTR, implement};

pub(crate) const TOAST_ACTIVATOR_CLSID: windows::core::GUID =
    windows::core::GUID::from_u128(0x4E1F6381_E90B_4BED_9156_A9013F718FE6);

/// Register the class object for this process. Idempotent; never blocks.
///
/// The registration lives on a thread of its own that joins the MTA and then
/// parks for good: COM calls `Activate` on an RPC thread without needing a
/// message loop, and the parked thread keeps the apartment — and with it the
/// registration — alive for the life of the process.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("tty7-toast-activator".into())
            .spawn(|| {
                // SAFETY: plain COM initialization of this new thread.
                if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
                    log::warn!("failed to initialize notification activator: {error}");
                    return;
                }
                let factory: IClassFactory = Factory.into();
                // SAFETY: the CLSID is a live constant and `factory` a valid
                // class object; COM holds its own reference from here on.
                let registered = unsafe {
                    CoRegisterClassObject(
                        &TOAST_ACTIVATOR_CLSID,
                        &factory,
                        CLSCTX_LOCAL_SERVER,
                        REGCLS_MULTIPLEUSE,
                    )
                };
                if let Err(e) = registered {
                    log::warn!("toast clicks from notification history will be ignored: {e}");
                    return;
                }
                loop {
                    std::thread::park();
                }
            });
        if let Err(e) = spawned {
            log::warn!("failed to start the toast activator thread: {e}");
        }
    });
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Option<&IUnknown>,
        iid: *const GUID,
        object: *mut *mut core::ffi::c_void,
    ) -> windows::core::Result<()> {
        if object.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: checked non-null above; COM's contract is that it is writable.
        unsafe { *object = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let callback: INotificationActivationCallback = Activator.into();
        // SAFETY: `iid` and `object` come straight from COM and were checked.
        unsafe { callback.query(iid, object).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(INotificationActivationCallback)]
struct Activator;

impl INotificationActivationCallback_Impl for Activator_Impl {
    fn Activate(
        &self,
        _app_user_model_id: &PCWSTR,
        invoked_args: &PCWSTR,
        _data: *const NOTIFICATION_USER_INPUT_DATA,
        _count: u32,
    ) -> windows::core::Result<()> {
        let launch = if invoked_args.is_null() {
            String::new()
        } else {
            // SAFETY: a non-null PCWSTR from COM is NUL-terminated and lives
            // for the duration of the call.
            unsafe { invoked_args.to_string() }.unwrap_or_default()
        };
        super::notifications::toast_activated(&launch);
        Ok(())
    }
}
