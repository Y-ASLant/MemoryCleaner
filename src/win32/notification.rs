use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::InitPropVariantFromStringAsVector;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
use windows::Win32::UI::Shell::{
    IShellLinkW, PropertiesSystem::IPropertyStore, SetCurrentProcessExplicitAppUserModelID,
    ShellLink,
};
use windows::core::{HSTRING, Interface};

use crate::win32::com::ComApartment;

pub const APP_USER_MODEL_ID: &str = "MemoryCleanerLite.App";

pub fn init() -> Result<()> {
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_USER_MODEL_ID))
            .context("SetCurrentProcessExplicitAppUserModelID failed")?;
    }
    ensure_start_menu_shortcut()?;
    Ok(())
}

fn create_notifier() -> Result<windows::UI::Notifications::ToastNotifier> {
    let manager = windows::core::factory::<
        ToastNotificationManager,
        windows::UI::Notifications::IToastNotificationManagerStatics,
    >()
    .context("ToastNotificationManager factory failed")?;
    let app_id = HSTRING::from(APP_USER_MODEL_ID);
    let notifier: windows::UI::Notifications::ToastNotifier = unsafe {
        let mut result = std::ptr::null_mut();
        (manager.vtable().CreateToastNotifierWithId)(
            manager.as_raw(),
            std::mem::transmute_copy(&app_id),
            &mut result,
        )
        .ok()?;
        Ok::<windows::UI::Notifications::ToastNotifier, windows::core::Error>(
            windows::UI::Notifications::ToastNotifier::from_raw(result),
        )
    }
    .context("CreateToastNotifierWithId failed")?;
    Ok(notifier)
}

fn is_blocked(mode: windows::UI::Notifications::NotificationSetting) -> bool {
    use windows::UI::Notifications::NotificationSetting as N;
    matches!(
        mode,
        N::DisabledForApplication
            | N::DisabledForUser
            | N::DisabledByGroupPolicy
            | N::DisabledByManifest
    )
}

/// Read on menu/dialog open. A failed query does not imply Windows blocked toasts.
pub fn blocked_by_windows() -> bool {
    ComApartment::run(|| Ok(is_blocked(create_notifier()?.Setting()?))).unwrap_or(false)
}

pub fn show(title: &str, body: &str) -> Result<()> {
    let xml = format!(
        r#"<toast><visual><binding template="ToastText02"><text id="1">{}</text><text id="2">{}</text></binding></visual></toast>"#,
        escape_xml(title),
        escape_xml(body),
    );

    ComApartment::run(|| {
        // 静态 WinRT 工厂缓存可能比已拆除的套间更长寿。
        // 本地激活，并在 `ComApartment::run` 返回前释放全部工厂。
        let doc: XmlDocument = unsafe {
            windows::Win32::System::WinRT::RoActivateInstance(&HSTRING::from(
                <XmlDocument as windows::core::RuntimeName>::NAME,
            ))
        }
        .context("XmlDocument activation failed")?
        .cast()?;
        doc.LoadXml(&HSTRING::from(xml))
            .context("toast XML load failed")?;

        let toast_factory = windows::core::factory::<
            ToastNotification,
            windows::UI::Notifications::IToastNotificationFactory,
        >()
        .context("ToastNotification factory failed")?;
        let toast: ToastNotification = unsafe {
            let mut result = std::ptr::null_mut();
            (toast_factory.vtable().CreateToastNotification)(
                toast_factory.as_raw(),
                doc.as_raw(),
                &mut result,
            )
            .ok()?;
            Ok::<ToastNotification, windows::core::Error>(ToastNotification::from_raw(result))
        }
        .context("CreateToastNotification failed")?;
        let notifier = create_notifier()?;
        notifier
            .Show(&toast)
            .context("ToastNotifier::Show failed")?;

        Ok(())
    })
}

fn ensure_start_menu_shortcut() -> Result<()> {
    let shortcut_path = start_menu_shortcut_path(std::env::var_os("APPDATA"))?;
    let exe = std::env::current_exe().context("current_exe failed")?;
    if shortcut_path.is_file() && shortcut_target_matches(&shortcut_path, &exe) {
        return Ok(());
    }

    if let Some(parent) = shortcut_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }

    ComApartment::run(|| {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .context("ShellLink failed")?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))
                .context("SetPath failed")?;
            link.SetArguments(&HSTRING::from(""))
                .context("SetArguments failed")?;

            let property_store: IPropertyStore =
                link.cast().context("IPropertyStore cast failed")?;
            let app_id = InitPropVariantFromStringAsVector(&HSTRING::from(APP_USER_MODEL_ID))
                .context("InitPropVariantFromStringAsVector failed")?;
            property_store
                .SetValue(&PKEY_AppUserModel_ID, &app_id)
                .context("SetValue PKEY_AppUserModel_ID failed")?;
            property_store
                .Commit()
                .context("property store Commit failed")?;

            let persist_file: IPersistFile = link.cast().context("IPersistFile cast failed")?;
            persist_file
                .Save(&HSTRING::from(shortcut_path.as_os_str()), true)
                .context("shortcut Save failed")?;
        }

        Ok(())
    })
}

/// 读取快捷方式目标路径并与 `current_exe` 比较。
/// 匹配或无法读取时返回 `true`（保守策略）。
fn shortcut_target_matches(shortcut_path: &Path, current_exe: &Path) -> bool {
    read_shortcut_target(shortcut_path)
        .ok()
        .and_then(|target| {
            let a = std::fs::canonicalize(target).ok()?;
            let b = std::fs::canonicalize(current_exe).ok()?;
            Some(a == b)
        })
        .unwrap_or(false)
}

/// 加载已有 `.lnk` 并返回其目标路径。
fn read_shortcut_target(shortcut_path: &Path) -> Result<PathBuf> {
    ComApartment::run(|| unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).context("ShellLink failed")?;
        let persist_file: IPersistFile = link.cast().context("IPersistFile cast failed")?;
        persist_file
            .Load(
                &HSTRING::from(shortcut_path.as_os_str()),
                windows::Win32::System::Com::STGM(0),
            )
            .context("shortcut Load failed")?;

        let mut buf = [0u16; MAX_PATH as usize];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0)
            .context("GetPath failed")?;

        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(PathBuf::from(OsString::from_wide(&buf[..len])))
    })
}

fn start_menu_shortcut_path(appdata: Option<OsString>) -> Result<PathBuf> {
    let base = appdata
        .filter(|path| !path.is_empty())
        .context("APPDATA not set")?;
    Ok(PathBuf::from(base)
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join(format!("{}.lnk", crate::version::APP_NAME)))
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{CO_E_NOTINITIALIZED, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, APTTYPEQUALIFIER_IMPLICIT_MTA,
        APTTYPEQUALIFIER_NONE, COINIT_MULTITHREADED, CoGetApartmentType, CoInitializeEx,
        CoUninitialize,
    };

    fn apartment_type() -> windows::core::Result<(APTTYPE, APTTYPEQUALIFIER)> {
        let mut apartment = APTTYPE::default();
        let mut qualifier = APTTYPEQUALIFIER::default();
        unsafe { CoGetApartmentType(&mut apartment, &mut qualifier) }?;
        Ok((apartment, qualifier))
    }

    fn assert_no_explicit_apartment() {
        // 其他线程持有 MTA 时，未初始化 COM 的线程也会报告隐式 MTA。
        match apartment_type() {
            Err(error) => assert_eq!(error.code(), CO_E_NOTINITIALIZED),
            Ok(actual) => assert_eq!(actual, (APTTYPE_MTA, APTTYPEQUALIFIER_IMPLICIT_MTA)),
        }
    }

    #[test]
    fn shortcut_path_preserves_long_appdata() {
        let base = PathBuf::from(r"C:\").join(r"用户目录\".repeat(80));
        let path = start_menu_shortcut_path(Some(base.clone().into_os_string())).unwrap();
        assert_eq!(
            path,
            base.join(r"Microsoft\Windows\Start Menu\Programs")
                .join(format!("{}.lnk", crate::version::APP_NAME))
        );
        assert!(start_menu_shortcut_path(None).is_err());
        assert!(start_menu_shortcut_path(Some(OsString::new())).is_err());
    }

    #[test]
    fn failed_toasts_release_thread_apartment() {
        std::thread::spawn(|| {
            assert_no_explicit_apartment();
            for _ in 0..3 {
                // U+0001 非法 XML，Show 无法提交可见 toast。
                show("invalid\u{1}", "body").expect_err("invalid toast XML must fail");
                assert_no_explicit_apartment();
            }
        })
        .join()
        .expect("COM regression thread");
    }

    #[test]
    fn failed_toast_restores_implicit_mta_while_another_thread_owns_it() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .expect("initialize MTA on the other thread");
        let result = std::thread::spawn(|| {
            let implicit = (APTTYPE_MTA, APTTYPEQUALIFIER_IMPLICIT_MTA);
            assert_eq!(apartment_type().expect("inherited MTA"), implicit);
            assert_no_explicit_apartment();
            show("invalid\u{1}", "body").expect_err("invalid toast XML must fail");
            assert_eq!(apartment_type().expect("restored MTA"), implicit);
        })
        .join();
        unsafe { CoUninitialize() };
        result.expect("implicit MTA regression thread");
    }

    #[test]
    fn failed_toasts_preserve_existing_sta_apartment() {
        std::thread::spawn(|| {
            assert_no_explicit_apartment();
            let caller = ComApartment::initialize().expect("caller STA");
            let original = apartment_type().expect("caller apartment");
            for _ in 0..3 {
                show("invalid\u{1}", "body").expect_err("invalid toast XML must fail");
                assert_eq!(apartment_type().expect("caller STA preserved"), original);
            }
            drop(caller);
            assert_no_explicit_apartment();
        })
        .join()
        .expect("COM regression thread");
    }

    #[test]
    fn incompatible_toasts_preserve_existing_mta_apartment() {
        std::thread::spawn(|| {
            assert_no_explicit_apartment();
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .expect("caller MTA");
            for _ in 0..3 {
                let error = show("invalid\u{1}", "body").expect_err("STA must reject caller MTA");
                assert_eq!(
                    error
                        .downcast_ref::<windows::core::Error>()
                        .expect("COM error")
                        .code(),
                    RPC_E_CHANGED_MODE,
                );
                assert_eq!(
                    apartment_type().expect("caller MTA preserved"),
                    (APTTYPE_MTA, APTTYPEQUALIFIER_NONE)
                );
            }
            unsafe { CoUninitialize() };
            assert_no_explicit_apartment();
        })
        .join()
        .expect("COM regression thread");
    }

    #[test]
    fn only_known_blocks_change_the_notification_label() {
        use windows::UI::Notifications::NotificationSetting as N;
        assert!(!is_blocked(N::Enabled));
        assert!(!is_blocked(N(999)));
        for mode in [
            N::DisabledForApplication,
            N::DisabledForUser,
            N::DisabledByGroupPolicy,
            N::DisabledByManifest,
        ] {
            assert!(is_blocked(mode));
        }
    }

    #[test]
    fn escape_xml_escapes_special_chars() {
        assert_eq!(escape_xml("a & b"), "a &amp; b");
        assert_eq!(escape_xml("<tag>"), "&lt;tag&gt;");
    }
}
