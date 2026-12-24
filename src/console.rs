//! Windows 控制台辅助：GUI 子系统的 exe 在命令行调用时附着到父进程控制台。

#[cfg(windows)]
pub fn attach_parent_console() {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };

    fn valid(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
        !handle.is_null() && handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
    }

    unsafe {
        // 从 PowerShell 管道 / 文件重定向启动时，标准句柄已经有效；
        // 千万不能为了 AttachConsole 把它们覆盖成 CONOUT$，否则输出会跑到隐藏控制台。
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        let stderr = GetStdHandle(STD_ERROR_HANDLE);
        let stdin = GetStdHandle(STD_INPUT_HANDLE);
        if valid(stdout) && valid(stderr) && valid(stdin) {
            return;
        }

        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let to_wide =
            |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let out_name = to_wide("CONOUT$");
        let out_handle = CreateFileW(
            out_name.as_ptr(),
            FILE_GENERIC_WRITE | FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        );
        if out_handle != INVALID_HANDLE_VALUE {
            if !valid(stdout) {
                SetStdHandle(STD_OUTPUT_HANDLE, out_handle);
            }
            if !valid(stderr) {
                SetStdHandle(STD_ERROR_HANDLE, out_handle);
            }
        }
        if !valid(stdin) {
            let in_name = to_wide("CONIN$");
            let in_handle = CreateFileW(
                in_name.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null_mut(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            );
            if in_handle != INVALID_HANDLE_VALUE {
                SetStdHandle(STD_INPUT_HANDLE, in_handle);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn attach_parent_console() {}
