//! 通过任务计划程序的登录任务（最高权限）实现开机自启。
//!
//! `HKCU\...\Run` 无法提权，每次登录都会触发 UAC
//!（或以无特权降级启动）。因此自启注册为使用最高权限的计划任务，
//! 无需提示即可提权启动。仍会删除旧版 Run 项，便于从旧版本迁移。

use std::os::windows::ffi::OsStrExt;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NONE_MAPPED, HLOCAL, VARIANT_FALSE, VARIANT_TRUE,
};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, LookupAccountNameW, PSID, SE_SID, SID_NAME_USE, SidTypeUser, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, RegDeleteValueW,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, IRegisteredTask, ITaskDefinition, ITaskFolder, ITaskService,
    ITaskSettings, TASK_ACTION_EXEC, TASK_ACTION_TYPE, TASK_CREATE, TASK_DONT_ADD_PRINCIPAL_ACE,
    TASK_IGNORE_REGISTRATION_TRIGGERS, TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_TYPE,
    TASK_RUNLEVEL_HIGHEST, TASK_TRIGGER_LOGON, TASK_TRIGGER_TYPE2, TASK_UPDATE, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Error, HRESULT, Interface, Owned, PCWSTR, PWSTR};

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

/// 旧版任务名；新版在此基础上追加进程用户的 SID。
const TASK_NAME: &str = "MemoryCleanerLite_Autostart";

/// 旧版自启位置（`HKCU\...\Run`），同步时删除以完成迁移。
const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

const TASK_NOT_FOUND_HRESULT: HRESULT = HRESULT(0x8007_0002_u32 as i32);

fn is_task_not_found(code: HRESULT) -> bool {
    code == TASK_NOT_FOUND_HRESULT
}

/// `sid` 必须在转换期间指向有效的 SID。
unsafe fn sid_string(sid: PSID) -> Result<BSTR> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text) }?;
    let _allocation = unsafe { Owned::new(HLOCAL(text.0.cast())) };
    Ok(BSTR::from_wide(unsafe { text.as_wide() }))
}

fn current_sid() -> Result<BSTR> {
    // TokenUser 在结构体之后写入 SID；整个缓冲区须按 TOKEN_USER 对齐。
    #[repr(C)]
    #[derive(Default)]
    struct UserBuffer {
        user: TOKEN_USER,
        sid: SE_SID,
    }

    crate::privileges::with_process_token(TOKEN_QUERY, |token| {
        let mut buffer = UserBuffer::default();
        let mut returned = 0;
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some((&raw mut buffer).cast()),
                size_of::<UserBuffer>() as u32,
                &mut returned,
            )
            .context("GetTokenInformation(TokenUser) failed")?;
            sid_string(buffer.user.User.Sid)
        }
    })
}

// 计划程序可回读 DOMAIN\user 或不带域的本地用户名。必须解析回 SID 再确认身份。
fn matches_user(user: &BSTR, sid: &BSTR) -> Result<bool> {
    if user == sid {
        return Ok(true);
    }
    if user.is_empty() || user.contains(&0) {
        return Ok(false);
    }
    let mut storage = SE_SID::default();
    let resolved = PSID((&raw mut storage).cast());
    let mut bytes = size_of::<SE_SID>() as u32;
    let mut domain = [0u16; 256];
    let mut length = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    let result = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            user,
            Some(resolved),
            &mut bytes,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut length,
            &mut kind,
        )
    };
    match result {
        Ok(()) => Ok(kind == SidTypeUser && unsafe { sid_string(resolved)? } == *sid),
        Err(error) if error.code() == Error::from(ERROR_NONE_MAPPED).code() => Ok(false),
        Err(error) => Err(error).context("LookupAccountNameW failed"),
    }
}

struct Startup {
    sid: BSTR,
    exe: BSTR,
}

impl Startup {
    fn current() -> Result<Self> {
        let exe = std::env::current_exe().context("current_exe unavailable")?;
        Ok(Self {
            sid: current_sid()?,
            exe: BSTR::from_wide(&exe.as_os_str().encode_wide().collect::<Vec<_>>()),
        })
    }

    fn task_name(&self) -> BSTR {
        BSTR::from(format!("{TASK_NAME}_{}", self.sid.display()))
    }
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

fn startup_definition(service: &ITaskService, startup: &Startup) -> Result<ITaskDefinition> {
    unsafe {
        let definition = service.NewTask(0)?;
        let principal = definition.Principal()?;
        principal.SetUserId(&startup.sid)?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
        let trigger: ILogonTrigger = definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?.cast()?;
        trigger.SetUserId(&startup.sid)?;
        let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
        // 路径与参数是独立字段；含空格的路径也不加引号。
        action.SetPath(&startup.exe)?;
        action.SetArguments(&BSTR::from(STARTUP_ARG))?;
        apply_resident_policy(&definition.Settings()?)?;
        Ok(definition)
    }
}

fn register(
    folder: &ITaskFolder,
    name: &BSTR,
    definition: &ITaskDefinition,
    flags: i32,
) -> Result<IRegisteredTask> {
    // 空凭据沿用定义中已验证的主体。迁移不得触发注册触发器。
    let empty = VARIANT::default();
    unsafe {
        folder.RegisterTaskDefinition(
            name,
            definition,
            flags | TASK_IGNORE_REGISTRATION_TRIGGERS.0,
            &empty,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        )
    }
    .context("ITaskFolder::RegisterTaskDefinition failed")
}

fn get_task(folder: &ITaskFolder, name: &BSTR) -> Result<Option<IRegisteredTask>> {
    match unsafe { folder.GetTask(name) } {
        Ok(task) => Ok(Some(task)),
        Err(error) if is_task_not_found(error.code()) => Ok(None),
        Err(error) => Err(error).context("ITaskFolder::GetTask failed"),
    }
}

fn definition_xml(definition: &ITaskDefinition) -> Result<BSTR> {
    let mut xml = BSTR::new();
    unsafe { definition.XmlText(&mut xml) }?;
    Ok(xml)
}

// 任务计划程序没有条件更新/删除。写入前重新打开任务，若快照已过期则放弃本次操作。
fn check_unchanged(folder: &ITaskFolder, name: &BSTR, xml: &BSTR) -> Result<()> {
    let task = get_task(folder, name)?.context("startup task was removed")?;
    let fresh = unsafe { task.Definition() }?;
    ensure!(definition_xml(&fresh)? == *xml, "startup task was edited");
    Ok(())
}

fn delete_unchanged(folder: &ITaskFolder, name: &BSTR, xml: &BSTR) -> Result<()> {
    check_unchanged(folder, name, xml)?;
    unsafe { folder.DeleteTask(name, 0) }.context("ITaskFolder::DeleteTask failed")
}

struct StartupTask {
    definition: ITaskDefinition,
    trigger: ILogonTrigger,
    unbound: bool,
    enabled: bool,
}

impl StartupTask {
    /// 只接管单一登录触发器和单一自启操作；不执行或删除用户添加的其他操作。
    fn inspect(definition: ITaskDefinition, startup: &Startup) -> Result<Option<Self>> {
        let principal = unsafe { definition.Principal() }?;
        let mut user = BSTR::new();
        let mut logon = TASK_LOGON_TYPE::default();
        unsafe {
            principal.UserId(&mut user)?;
            principal.LogonType(&mut logon)?;
        }
        if logon != TASK_LOGON_INTERACTIVE_TOKEN || !matches_user(&user, &startup.sid)? {
            return Ok(None);
        }

        let actions = unsafe { definition.Actions() }?;
        let mut count = 0;
        unsafe { actions.Count(&mut count) }?;
        if count != 1 {
            return Ok(None);
        }
        let action = unsafe { actions.get_Item(1) }?;
        let mut kind = TASK_ACTION_TYPE::default();
        unsafe { action.Type(&mut kind) }?;
        if kind != TASK_ACTION_EXEC {
            return Ok(None);
        }
        let exec: IExecAction = action.cast()?;
        let mut path = BSTR::new();
        let mut args = BSTR::new();
        unsafe {
            exec.Path(&mut path)?;
            exec.Arguments(&mut args)?;
        }
        if args != STARTUP_ARG
            || unsafe { CompareStringOrdinal(&path, &startup.exe, true) } != CSTR_EQUAL
        {
            return Ok(None);
        }

        let triggers = unsafe { definition.Triggers() }?;
        unsafe { triggers.Count(&mut count) }?;
        if count != 1 {
            return Ok(None);
        }
        let trigger = unsafe { triggers.get_Item(1) }?;
        let mut kind = TASK_TRIGGER_TYPE2::default();
        unsafe { trigger.Type(&mut kind) }?;
        if kind != TASK_TRIGGER_LOGON {
            return Ok(None);
        }
        let trigger: ILogonTrigger = trigger.cast()?;
        let mut bound = BSTR::new();
        let mut enabled = VARIANT_FALSE;
        let mut trigger_enabled = VARIANT_FALSE;
        unsafe {
            trigger.UserId(&mut bound)?;
            trigger.Enabled(&mut trigger_enabled)?;
            definition.Settings()?.Enabled(&mut enabled)?;
        }
        if !bound.is_empty() && !matches_user(&bound, &startup.sid)? {
            return Ok(None);
        }
        Ok(Some(Self {
            definition,
            trigger,
            unbound: bound.is_empty(),
            enabled: enabled != VARIANT_FALSE && trigger_enabled != VARIANT_FALSE,
        }))
    }

    fn prepare(&self, startup: &Startup, operation: Operation, source: Source) -> Result<bool> {
        if !self.enabled && operation != Operation::Enable {
            return Ok(false);
        }
        let settings = unsafe { self.definition.Settings() }?;
        if !self.enabled {
            unsafe {
                settings.SetEnabled(VARIANT_TRUE)?;
                self.trigger.SetEnabled(VARIANT_TRUE)?;
            }
        }
        let changed = migrate_policy(&settings)?;
        if source == Source::Legacy || self.unbound || !self.enabled || changed {
            unsafe {
                self.definition.Principal()?.SetUserId(&startup.sid)?;
                self.trigger.SetUserId(&startup.sid)?;
            }
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Source {
    Scoped,
    Legacy,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Operation {
    Migrate,
    Enable,
    Disable,
}

fn sync_tasks(operation: Operation) -> Result<()> {
    let startup = Startup::current()?;
    let service = connect()?;
    let folder = unsafe { service.GetFolder(&BSTR::from("\\")) }?;
    let name = startup.task_name();
    let legacy_name = BSTR::from(TASK_NAME);
    let scoped = match get_task(&folder, &name)? {
        Some(task) => {
            let owned = StartupTask::inspect(unsafe { task.Definition() }?, &startup)?
                .context("startup task name is occupied by a different task")?;
            if operation == Operation::Migrate && !owned.enabled {
                return Ok(());
            }
            Some(owned)
        }
        None => None,
    };
    let legacy = match get_task(&folder, &legacy_name)? {
        Some(task) => StartupTask::inspect(unsafe { task.Definition() }?, &startup)?
            .filter(|task| operation != Operation::Migrate || task.enabled),
        None => None,
    };

    if operation == Operation::Disable {
        if let Some(task) = legacy {
            delete_unchanged(&folder, &legacy_name, &definition_xml(&task.definition)?)?;
        }
        if let Some(task) = scoped {
            delete_unchanged(&folder, &name, &definition_xml(&task.definition)?)?;
        }
        return Ok(());
    }

    if let Some(task) = scoped {
        let original = definition_xml(&task.definition)?;
        if task.prepare(&startup, operation, Source::Scoped)? {
            check_unchanged(&folder, &name, &original)?;
            register(
                &folder,
                &name,
                &task.definition,
                TASK_UPDATE.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
            )?;
        }
        if let Some(old) = legacy {
            delete_unchanged(&folder, &legacy_name, &definition_xml(&old.definition)?)?;
        }
    } else if let Some(old) = legacy {
        // 迁移原定义，保留延迟等设置。仅创建，不覆盖并发创建的同名任务。
        let original = definition_xml(&old.definition)?;
        if !old.prepare(&startup, operation, Source::Legacy)? {
            return Ok(());
        }
        check_unchanged(&folder, &legacy_name, &original)?;
        let created = register(&folder, &name, &old.definition, TASK_CREATE.0)?;
        let created_xml = definition_xml(&unsafe { created.Definition() }?)?;
        if let Err(error) = delete_unchanged(&folder, &legacy_name, &original) {
            // 原任务被修改、禁用或移除，撤销新副本，不能留下两个自启入口。
            delete_unchanged(&folder, &name, &created_xml)
                .with_context(|| format!("failed to roll back startup migration: {error:#}"))?;
            return Err(error);
        }
    } else if operation == Operation::Enable {
        let definition = startup_definition(&service, &startup)?;
        register(&folder, &name, &definition, TASK_CREATE.0)?;
    }
    Ok(())
}

/// 只更新已有且启用的任务，不因应用启动而恢复用户删除或禁用的任务。
pub fn migrate_existing() -> Result<()> {
    ComApartment::run(|| sync_tasks(Operation::Migrate))
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    ComApartment::run(|| {
        sync_tasks(if enabled {
            Operation::Enable
        } else {
            Operation::Disable
        })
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
    use windows::Win32::System::TaskScheduler::TASK_RUNLEVEL_TYPE;

    fn fixture() -> Result<Startup> {
        Ok(Startup {
            sid: current_sid()?,
            exe: BSTR::from(r"C:\Program Files\内存清理\MemoryCleanerLite.exe"),
        })
    }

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
            let startup = fixture()?;
            let definition = startup_definition(&connect()?, &startup)?;
            let action: IExecAction = definition.Actions()?.get_Item(1)?.cast()?;
            let mut path = BSTR::default();
            let mut args = BSTR::default();
            action.Path(&mut path)?;
            action.Arguments(&mut args)?;
            assert_eq!(path, startup.exe);
            assert_eq!(args, "--startup");
            let mut trigger = TASK_TRIGGER_TYPE2::default();
            definition.Triggers()?.get_Item(1)?.Type(&mut trigger)?;
            assert_eq!(trigger, TASK_TRIGGER_LOGON);
            let logon: ILogonTrigger = definition.Triggers()?.get_Item(1)?.cast()?;
            let mut user = BSTR::new();
            logon.UserId(&mut user)?;
            assert!(matches_user(&user, &startup.sid)?);
            let mut principal = BSTR::new();
            definition.Principal()?.UserId(&mut principal)?;
            assert!(matches_user(&principal, &startup.sid)?);
            let mut level = TASK_RUNLEVEL_TYPE::default();
            definition.Principal()?.RunLevel(&mut level)?;
            assert_eq!(level, TASK_RUNLEVEL_HIGHEST);
            assert_resident(&definition.Settings()?)
        })
    }

    #[test]
    fn startup_task_names_are_user_scoped() -> Result<()> {
        let mut startup = fixture()?;
        let first = startup.task_name();
        assert!(first.starts_with(&TASK_NAME.encode_utf16().collect::<Vec<_>>()));
        assert!(first.ends_with(&startup.sid));
        startup.sid = BSTR::from("S-1-5-21-1-2-3-9999");
        assert_ne!(first, startup.task_name());
        Ok(())
    }

    #[test]
    fn migration_rejects_foreign_principals_triggers_and_actions() -> Result<()> {
        ComApartment::run(|| unsafe {
            let startup = fixture()?;
            let service = connect()?;
            let definition = startup_definition(&service, &startup)?;
            let other = BSTR::from("S-1-5-21-1-2-3-9999");
            let principal = definition.Principal()?;
            principal.SetUserId(&other)?;
            assert!(StartupTask::inspect(definition.clone(), &startup)?.is_none());
            principal.SetUserId(&startup.sid)?;
            let trigger: ILogonTrigger = definition.Triggers()?.get_Item(1)?.cast()?;
            trigger.SetUserId(&other)?;
            assert!(StartupTask::inspect(definition.clone(), &startup)?.is_none());
            trigger.SetUserId(&startup.sid)?;
            let action: IExecAction = definition.Actions()?.get_Item(1)?.cast()?;
            action.SetPath(&BSTR::from(r"C:\Other\MemoryCleanerLite.exe"))?;
            assert!(StartupTask::inspect(definition.clone(), &startup)?.is_none());
            action.SetPath(&startup.exe)?;
            action.SetArguments(&BSTR::from("--other"))?;
            assert!(StartupTask::inspect(definition.clone(), &startup)?.is_none());
            action.SetArguments(&BSTR::from(STARTUP_ARG))?;
            definition.Actions()?.Create(TASK_ACTION_EXEC)?;
            assert!(StartupTask::inspect(definition, &startup)?.is_none());
            Ok(())
        })
    }

    #[test]
    fn legacy_trigger_is_scoped_without_losing_delay_or_enabling_disabled_tasks() -> Result<()> {
        ComApartment::run(|| unsafe {
            let startup = fixture()?;
            let definition = startup_definition(&connect()?, &startup)?;
            let triggers = definition.Triggers()?;
            triggers.Clear()?;
            let trigger: ILogonTrigger = triggers.Create(TASK_TRIGGER_LOGON)?.cast()?;
            trigger.SetDelay(&BSTR::from("PT45S"))?;
            let settings = definition.Settings()?;
            settings.SetEnabled(VARIANT_FALSE)?;
            let task = StartupTask::inspect(definition.clone(), &startup)?.unwrap();
            assert!(!task.prepare(&startup, Operation::Migrate, Source::Legacy)?);
            let mut bound = BSTR::new();
            trigger.UserId(&mut bound)?;
            assert!(bound.is_empty());
            settings.SetEnabled(VARIANT_TRUE)?;
            trigger.SetEnabled(VARIANT_FALSE)?;
            let task = StartupTask::inspect(definition.clone(), &startup)?.unwrap();
            assert!(!task.prepare(&startup, Operation::Migrate, Source::Legacy)?);
            trigger.SetEnabled(VARIANT_TRUE)?;
            let task = StartupTask::inspect(definition.clone(), &startup)?.unwrap();
            assert!(task.prepare(&startup, Operation::Migrate, Source::Legacy)?);
            trigger.UserId(&mut bound)?;
            assert!(matches_user(&bound, &startup.sid)?);
            let mut delay = BSTR::new();
            trigger.Delay(&mut delay)?;
            assert_eq!(delay, "PT45S");
            let task = StartupTask::inspect(definition, &startup)?.unwrap();
            assert!(!task.prepare(&startup, Operation::Migrate, Source::Scoped)?);
            Ok(())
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
