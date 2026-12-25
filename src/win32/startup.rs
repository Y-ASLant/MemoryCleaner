//! 通过任务计划程序的登录任务（最高权限）实现开机自启。
//!
//! `HKCU\...\Run` 无法提权，每次登录都会触发 UAC
//!（或以无特权降级启动）。因此自启注册为使用最高权限的计划任务，
//! 无需提示即可提权启动。仍会删除旧版 Run 项，便于从旧版本迁移。

use anyhow::{Context, Result};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, VARIANT_FALSE};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, RegDeleteValueW,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ITaskDefinition, ITaskFolder, ITaskService, ITaskSettings, TASK_ACTION_EXEC,
    TASK_CREATE_OR_UPDATE, TASK_DONT_ADD_PRINCIPAL_ACE, TASK_IGNORE_REGISTRATION_TRIGGERS,
    TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_TYPE, TASK_RUNLEVEL_HIGHEST, TASK_TRIGGER_LOGON,
    TASK_UPDATE, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Error, HRESULT, Interface, PCWSTR};

use super::wide_null;
use crate::version::PROCESS_BASE_NAME;
use crate::win32::com::ComApartment;
use crate::win32::elevation::ELEVATED_ARG;
use crate::win32::handle::OwnedRegistryKey;

/// 静默登录自启的注册表/CLI 标志（仅托盘，无主窗口）。
pub const STARTUP_ARG: &str = "--startup";

pub fn is_startup_launch() -> bool {
    std::env::args().any(|arg| arg == STARTUP_ARG)
}

/// 传给提权子进程的参数，使启动模式在 UAC 重拉起后仍保留。
pub fn elevation_relaunch_args() -> String {
    if is_startup_launch() {
        format!("{ELEVATED_ARG} {STARTUP_ARG}")
    } else {
        ELEVATED_ARG.to_string()
    }
}

/// 任务计划程序根目录中的任务名。
const TASK_NAME: &str = "MemoryCleanerLite_Autostart";

/// 旧版自启位置（`HKCU\...\Run`），同步时删除以完成迁移。
const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

const TASK_NOT_FOUND_HRESULT: HRESULT = HRESULT(0x8007_0002_u32 as i32);

fn is_task_not_found(code: HRESULT) -> bool {
    code == TASK_NOT_FOUND_HRESULT
}

fn connect() -> Result<ITaskService> {
    let service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(TaskScheduler) failed")?;
    let empty = VARIANT::default();
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }
        .context("ITaskService::Connect failed")?;
    Ok(service)
}

fn apply_resident_policy(settings: &ITaskSettings) -> Result<()> {
    unsafe {
        settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
        settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
        settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
    }
    Ok(())
}

fn migrate_policy(settings: &ITaskSettings) -> Result<bool> {
    let mut enabled = VARIANT_FALSE;
    let mut limit = BSTR::default();
    let mut stop = VARIANT_FALSE;
    let mut disallow = VARIANT_FALSE;
    unsafe {
        settings.Enabled(&mut enabled)?;
        if enabled == VARIANT_FALSE {
            return Ok(false);
        }
        settings.ExecutionTimeLimit(&mut limit)?;
        settings.StopIfGoingOnBatteries(&mut stop)?;
        settings.DisallowStartIfOnBatteries(&mut disallow)?;
    }
    if limit == "PT0S" && stop == VARIANT_FALSE && disallow == VARIANT_FALSE {
        return Ok(false);
    }
    apply_resident_policy(settings)?;
    Ok(true)
}

fn startup_definition(service: &ITaskService, exe: &str) -> Result<ITaskDefinition> {
    unsafe {
        let definition = service.NewTask(0)?;
        let principal = definition.Principal()?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
        definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
        let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
        // 路径与参数是独立字段；含空格的路径也不加引号。
        action.SetPath(&BSTR::from(exe))?;
        action.SetArguments(&BSTR::from(STARTUP_ARG))?;
        apply_resident_policy(&definition.Settings()?)?;
        Ok(definition)
    }
}

fn register(folder: &ITaskFolder, definition: &ITaskDefinition, flags: i32) -> Result<()> {
    // 空凭据沿用定义中的主体；迁移时不以当前用户替换原登录身份。
    let empty = VARIANT::default();
    let mut logon = TASK_LOGON_TYPE::default();
    unsafe {
        definition.Principal()?.LogonType(&mut logon)?;
        folder
            .RegisterTaskDefinition(
                &BSTR::from(TASK_NAME),
                definition,
                flags,
                &empty,
                &empty,
                logon,
                &empty,
            )
            .context("ITaskFolder::RegisterTaskDefinition failed")?;
    }
    Ok(())
}

/// 只更新已有且启用的任务，不因应用启动而恢复用户删除或禁用的任务。
pub fn migrate_existing() -> Result<()> {
    ComApartment::run(|| {
        let service = connect()?;
        let folder = unsafe { service.GetFolder(&BSTR::from("\\")) }?;
        let task = match unsafe { folder.GetTask(&BSTR::from(TASK_NAME)) } {
            Ok(task) => task,
            Err(error) if is_task_not_found(error.code()) => return Ok(()),
            Err(error) => return Err(error).context("ITaskFolder::GetTask failed"),
        };
        let definition = unsafe { task.Definition() }?;
        let settings = unsafe { definition.Settings() }?;
        // 定义是快照；提交前再确认已注册的任务仍启用。
        if migrate_policy(&settings)? && unsafe { task.Enabled()? } != VARIANT_FALSE {
            // UPDATE 不会重新创建已删除的任务，也不应触发注册触发器或修改主体 ACL。
            register(
                &folder,
                &definition,
                TASK_UPDATE.0 | TASK_IGNORE_REGISTRATION_TRIGGERS.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
            )?;
        }
        Ok(())
    })
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    ComApartment::run(|| {
        let service = connect()?;
        let folder = unsafe { service.GetFolder(&BSTR::from("\\")) }?;
        if enabled {
            let exe = std::env::current_exe().context("current_exe unavailable")?;
            let definition =
                startup_definition(&service, exe.to_str().context("invalid executable path")?)?;
            register(&folder, &definition, TASK_CREATE_OR_UPDATE.0)
        } else {
            match unsafe { folder.DeleteTask(&BSTR::from(TASK_NAME), 0) } {
                Ok(()) => Ok(()),
                Err(error) if is_task_not_found(error.code()) => Ok(()),
                Err(error) => Err(error).context("ITaskFolder::DeleteTask failed"),
            }
        }
    })?;
    delete_value_best_effort();
    Ok(())
}

fn win32_ok(status: windows::Win32::Foundation::WIN32_ERROR) -> Result<()> {
    if status.is_ok() {
        Ok(())
    } else {
        Err(Error::from(status).into())
    }
}

fn delete_value_best_effort() {
    let subkey = wide_null(RUN_KEY_PATH);
    let value_name = wide_null(PROCESS_BASE_NAME);
    let mut key = HKEY::default();
    let status = unsafe {
        windows::Win32::System::Registry::RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            windows::Win32::System::Registry::REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if !status.is_ok() {
        return;
    }
    let key = unsafe { OwnedRegistryKey::from_raw(key) };
    let delete = unsafe { RegDeleteValueW(key.raw(), PCWSTR(value_name.as_ptr())) };
    if let Err(error) = win32_ok(delete) {
        let missing = delete == ERROR_FILE_NOT_FOUND;
        if !missing {
            crate::log_msg(&format!(
                "[startup] legacy Run value delete failed: {error:#}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::VARIANT_TRUE;
    use windows::Win32::System::TaskScheduler::{TASK_RUNLEVEL_TYPE, TASK_TRIGGER_TYPE2};

    fn assert_resident(settings: &ITaskSettings) -> Result<()> {
        let mut limit = BSTR::default();
        let mut stop = VARIANT_TRUE;
        let mut disallow = VARIANT_TRUE;
        unsafe {
            settings.ExecutionTimeLimit(&mut limit)?;
            settings.StopIfGoingOnBatteries(&mut stop)?;
            settings.DisallowStartIfOnBatteries(&mut disallow)?;
        }
        assert_eq!(limit, "PT0S");
        assert_eq!(stop, VARIANT_FALSE);
        assert_eq!(disallow, VARIANT_FALSE);
        Ok(())
    }

    #[test]
    fn logon_definition_keeps_path_and_arguments_separate() -> Result<()> {
        ComApartment::run(|| unsafe {
            let exe = r"C:\Program Files\内存清理\MemoryCleanerLite.exe";
            let definition = startup_definition(&connect()?, exe)?;
            let action: IExecAction = definition.Actions()?.get_Item(1)?.cast()?;
            let mut path = BSTR::default();
            let mut args = BSTR::default();
            action.Path(&mut path)?;
            action.Arguments(&mut args)?;
            assert_eq!(path, exe);
            assert_eq!(args, "--startup");
            let mut trigger = TASK_TRIGGER_TYPE2::default();
            definition.Triggers()?.get_Item(1)?.Type(&mut trigger)?;
            assert_eq!(trigger, TASK_TRIGGER_LOGON);
            let mut level = TASK_RUNLEVEL_TYPE::default();
            definition.Principal()?.RunLevel(&mut level)?;
            assert_eq!(level, TASK_RUNLEVEL_HIGHEST);
            assert_resident(&definition.Settings()?)
        })
    }

    #[test]
    fn migration_repairs_each_limit_once_and_skips_disabled_tasks() -> Result<()> {
        ComApartment::run(|| unsafe {
            let definition = connect()?.NewTask(0)?;
            let settings = definition.Settings()?;
            settings.SetEnabled(VARIANT_FALSE)?;
            settings.SetExecutionTimeLimit(&BSTR::from("PT72H"))?;
            assert!(!migrate_policy(&settings)?);
            let mut enabled = VARIANT_TRUE;
            settings.Enabled(&mut enabled)?;
            assert_eq!(enabled, VARIANT_FALSE);
            settings.SetEnabled(VARIANT_TRUE)?;
            settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
            assert!(migrate_policy(&settings)?);
            assert_resident(&settings)?;
            settings.SetStopIfGoingOnBatteries(VARIANT_TRUE)?;
            assert!(migrate_policy(&settings)?);
            assert_resident(&settings)?;
            settings.SetDisallowStartIfOnBatteries(VARIANT_TRUE)?;
            assert!(migrate_policy(&settings)?);
            assert_resident(&settings)?;
            assert!(!migrate_policy(&settings)?);
            Ok(())
        })
    }

    #[test]
    fn task_query_only_treats_missing_task_as_absent() {
        assert!(is_task_not_found(TASK_NOT_FOUND_HRESULT));
        assert!(!is_task_not_found(HRESULT(0x8007_0005_u32 as i32)));
    }
}
