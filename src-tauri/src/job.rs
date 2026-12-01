//! Windows Job Object。
//! セッションの bash.exe をJobに入れておくと、その子孫（claude / MCPサーバー / 実行コマンド）も
//! 同じJobに入る。ハンドルを閉じた時点（セッションを閉じた時・アプリ終了時）にまとめて終了する。

#[cfg(windows)]
mod imp {
    use std::{ffi::c_void, mem, ptr};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    pub struct Job(HANDLE);

    // HANDLE は生ポインタだが、カーネルオブジェクトのハンドルはスレッド間で共有して問題ない
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn for_process(pid: u32) -> Result<Job, String> {
            unsafe {
                let job = CreateJobObjectW(ptr::null(), ptr::null());
                if job.is_null() {
                    return Err("CreateJobObjectW に失敗しました".into());
                }
                let job = Job(job);

                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err("SetInformationJobObject に失敗しました".into());
                }

                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return Err(format!("プロセス {pid} を開けませんでした"));
                }
                let ok = AssignProcessToJobObject(job.0, process);
                CloseHandle(process);
                if ok == 0 {
                    return Err("AssignProcessToJobObject に失敗しました".into());
                }
                Ok(job)
            }
        }
    }

    impl Job {
        /// Job に入っているプロセスの ID。取れなければ空
        pub fn pids(&self) -> Vec<u32> {
            let mut cap = 64usize;
            loop {
                // JOBOBJECT_BASIC_PROCESS_ID_LIST は可変長（2 つの u32 に続いて ID の配列）なので、usize の並びで領域を取る
                let header = mem::size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() / mem::size_of::<usize>();
                let mut buf = vec![0usize; header + cap];
                let bytes = (buf.len() * mem::size_of::<usize>()) as u32;
                let list = unsafe {
                    QueryInformationJobObject(self.0, JobObjectBasicProcessIdList, buf.as_mut_ptr() as *mut c_void, bytes, ptr::null_mut());
                    &*(buf.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST)
                };
                let (assigned, listed) = (list.NumberOfAssignedProcesses as usize, list.NumberOfProcessIdsInList as usize);
                if listed < assigned && cap < assigned {
                    cap = assigned + 16;
                    continue;
                }
                let ids = unsafe { std::slice::from_raw_parts(list.ProcessIdList.as_ptr(), listed) };
                return ids.iter().map(|&p| p as u32).collect();
            }
        }
    }

    pub fn terminate(pid: u32, exit_code: u32) {
        unsafe {
            let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !process.is_null() {
                TerminateProcess(process, exit_code);
                CloseHandle(process);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    /// Windows以外では何もしない（開発・動作確認用）
    pub struct Job;
    impl Job {
        pub fn for_process(_pid: u32) -> Result<Job, String> {
            Ok(Job)
        }
        pub fn pids(&self) -> Vec<u32> {
            Vec::new()
        }
    }
    pub fn terminate(_pid: u32, _exit_code: u32) {}
}

pub use imp::{terminate, Job};
