use super::host;
use crate::platform::{self, Handle, PipeSecurity, quote_arg, wide, wincheck};
use anyhow::{Context, Result, ensure};
use std::{mem::size_of, os::windows::io::AsRawHandle, path::PathBuf, ptr::null, time::Duration};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Security::{SECURITY_ATTRIBUTES, SetTokenInformation, TokenSessionId},
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{JobObjects::*, Pipes::*, Threading::*},
};

const SYSTEM: &str = "S-1-5-18";
const PIPE_PREFIX: &str = r"\\.\pipe\worklink-locked-screen-";

pub(super) struct Worker {
    process: Handle,
    _job: Handle,
    pid: u32,
}

pub(super) async fn start(session: u32) -> Result<(NamedPipeServer, Worker)> {
    ensure!(
        platform::session_id()? == 0,
        "锁屏远控需要安装并启动 WorkLink Windows 服务"
    );
    let name = format!("{PIPE_PREFIX}{}", uuid::Uuid::new_v4());
    // 登录桌面的键鼠只接受服务创建的这一条本机管道。
    let pipe = {
        let mut security = PipeSecurity::system_only()?;
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .create_with_security_attributes_raw(
                    &name,
                    (&mut security.attrs as *mut SECURITY_ATTRIBUTES).cast(),
                )?
        }
    };
    let worker = tokio::task::spawn_blocking(move || spawn(session, &name)).await??;
    tokio::time::timeout(Duration::from_secs(8), pipe.connect())
        .await
        .context("锁屏助手启动超时")??;
    let mut pid = 0;
    wincheck(unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) })?;
    ensure!(pid == worker.pid, "锁屏助手进程身份不匹配");
    Ok((pipe, worker))
}

fn spawn(session: u32, name: &str) -> Result<Worker> {
    let exe = std::env::current_exe()?;
    let parent = std::process::id().to_string();
    let mut command = wide(format!(
        "{} screen-worker {} {}",
        quote_arg(&exe.to_string_lossy()),
        quote_arg(name),
        parent
    ));
    let exe = wide(&exe);
    let directory = wide(
        PathBuf::from(std::env::var_os("SystemRoot").context("找不到 Windows 系统目录")?)
            .join("System32"),
    );
    let desktop = wide("winsta0\\Winlogon");
    let service_token = platform::execution_token(SYSTEM, true)?;
    unsafe {
        // Session 0 里的服务无法访问用户屏幕，让短生命周期子进程进入目标会话。
        wincheck(SetTokenInformation(
            service_token.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            size_of::<u32>() as u32,
        ))?;
        let job = Handle(CreateJobObjectW(null(), null()));
        ensure!(!job.0.is_null(), "无法约束锁屏助手的生命周期");
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        wincheck(SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_ptr().cast_mut(),
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        wincheck(CreateProcessAsUserW(
            service_token.0,
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
            null(),
            directory.as_ptr(),
            &startup,
            &mut info,
        ))?;
        let thread = Handle(info.hThread);
        let process = Handle(info.hProcess);
        if let Err(error) = wincheck(AssignProcessToJobObject(job.0, process.0)) {
            TerminateProcess(process.0, 1);
            return Err(error);
        }
        ensure!(ResumeThread(thread.0) != u32::MAX, "无法启动锁屏助手线程");
        Ok(Worker {
            process,
            _job: job,
            pid: info.dwProcessId,
        })
    }
}

impl Worker {
    pub(super) async fn finish(self) {
        let _ = tokio::task::spawn_blocking(move || {
            // 正常断线先给助手时间释放按键，异常退出时由作业对象回收。
            let _worker = self;
            unsafe { WaitForSingleObject(_worker.process.0, 800) };
        })
        .await;
    }
}

pub async fn run(name: String, parent: u32) -> Result<()> {
    ensure!(
        platform::current_sid()? == SYSTEM && platform::session_id()? != 0,
        "锁屏助手需要由 WorkLink 服务启动"
    );
    ensure!(
        name.strip_prefix(PIPE_PREFIX)
            .is_some_and(|value| uuid::Uuid::parse_str(value).is_ok()),
        "锁屏助手管道名无效"
    );
    let pipe = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)?;
    let mut pid = 0;
    wincheck(unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) })?;
    ensure!(
        pid == parent && platform::process_sid(pid)? == SYSTEM,
        "锁屏助手服务身份不匹配"
    );
    host::run(pipe, true, CancellationToken::new()).await
}
