//! Windows 回收站批量操作的结构化协议。
//!
//! 用户路径只通过子进程 stdin 传入，绝不拼接进 PowerShell 脚本或命令行。
//! 协议解析与进程结果判定刻意不依赖 Windows API，以便在 macOS 上覆盖
//! 乱序、重复、缺失、伪造成功和进程异常等安全反例。

// 协议与脚本在 Windows 生产路径使用；其他平台仅由 `#[cfg(test)]` 测试使用。
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use serde::{Deserialize, Serialize};

pub(crate) const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RecycleRequest<'a> {
    protocol: u32,
    count: usize,
    items: Vec<RecycleRequestItem<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RecycleRequestItem<'a> {
    index: usize,
    path: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RecycleResponseLine {
    index: usize,
    status: String,
    error: String,
    code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecycleCommand {
    pub program: &'static str,
    pub args: Vec<String>,
    pub stdin_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeError {
    ProcessExit(Option<i32>),
    TimedOut,
    EmptyOutput,
    InvalidJson {
        line: usize,
        message: String,
    },
    IndexOutOfRange {
        index: usize,
        expected: usize,
    },
    DuplicateIndex(usize),
    UnknownStatus {
        index: usize,
        status: String,
    },
    InconsistentSuccess {
        index: usize,
        code: i32,
        error: String,
    },
    MissingIndices(Vec<usize>),
}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProcessExit(code) => write!(f, "PowerShell 进程未成功退出: {code:?}"),
            Self::TimedOut => write!(f, "PowerShell 回收站操作超时"),
            Self::EmptyOutput => write!(f, "PowerShell 没有返回任何逐项结果"),
            Self::InvalidJson { line, message } => {
                write!(f, "PowerShell 输出第 {line} 行不是有效结果 JSON: {message}")
            }
            Self::IndexOutOfRange { index, expected } => {
                write!(f, "结果 index {index} 越界（请求数量 {expected}）")
            }
            Self::DuplicateIndex(index) => write!(f, "结果 index {index} 重复"),
            Self::UnknownStatus { index, status } => {
                write!(f, "index {index} 返回未知 status: {status}")
            }
            Self::InconsistentSuccess { index, code, error } => {
                write!(f, "index {index} 伪造成功：code={code}, error={error:?}")
            }
            Self::MissingIndices(indices) => {
                write!(f, "缺少逐项结果 index: {indices:?}")
            }
        }
    }
}

impl std::error::Error for MergeError {}

/// Windows 只接受完整盘符绝对路径或 UNC/verbatim 路径。
/// 该判断按 Windows 词法实现，可在 macOS 上测试；不接触文件系统。
pub(crate) fn validate_path_shape(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("空路径".to_string());
    }
    if path.chars().any(|c| c.is_control()) {
        return Err("路径包含控制字符/NUL".to_string());
    }
    if path.split(['/', '\\']).any(|component| component == "..") {
        return Err("路径包含目录遍历 (..)".to_string());
    }
    let bytes = path.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc_or_verbatim = path.starts_with(r"\\");
    if drive_absolute || unc_or_verbatim {
        Ok(())
    } else {
        Err("回收站只接受完整绝对路径（不接受相对/盘符相对路径）".to_string())
    }
}

/// 路径列表 -> JSON 请求。index 由位置唯一确定，重复路径也有独立 index。
pub(crate) fn encode_request(paths: &[String]) -> Result<String, serde_json::Error> {
    let items = paths
        .iter()
        .enumerate()
        .map(|(index, path)| RecycleRequestItem {
            index,
            path: path.as_str(),
        })
        .collect::<Vec<_>>();
    let request = RecycleRequest {
        protocol: PROTOCOL_VERSION,
        count: items.len(),
        items,
    };
    serde_json::to_string(&request)
}

/// 命令行只包含固定参数和固定脚本；请求 JSON 必须走 stdin。
pub(crate) fn build_command(paths: &[String]) -> Result<RecycleCommand, serde_json::Error> {
    Ok(RecycleCommand {
        program: "powershell",
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            powershell_recycle_batch_script().to_string(),
        ],
        stdin_json: encode_request(paths)?,
    })
}

/// 严格按 index 合并。只有：
/// - 进程退出码为 0 且未超时；
/// - 每个预期 index 恰好出现一次；
/// - 没有越界 index、非法 JSON 或自相矛盾的成功记录；
///
/// 才返回与请求顺序一致的逐项成败。否则整批结果不可信，返回 Err，
/// 调用方不得猜测回填任何成功项，也不得走永久删除兜底。若异常发生前
/// 已有部分项实际进入回收站，磁盘状态需另行核对，不能反向断言“全部仍在”。
pub(crate) fn merge_output(
    expected_count: usize,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: &str,
) -> Result<Vec<bool>, MergeError> {
    if timed_out {
        return Err(MergeError::TimedOut);
    }
    if exit_code != Some(0) {
        return Err(MergeError::ProcessExit(exit_code));
    }

    let mut slots: Vec<Option<RecycleResponseLine>> = (0..expected_count).map(|_| None).collect();
    let mut received = 0usize;

    for (line_index, raw_line) in stdout.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let response: RecycleResponseLine =
            serde_json::from_str(line).map_err(|error| MergeError::InvalidJson {
                line: line_index + 1,
                message: error.to_string(),
            })?;

        if response.index >= expected_count {
            return Err(MergeError::IndexOutOfRange {
                index: response.index,
                expected: expected_count,
            });
        }
        if slots[response.index].is_some() {
            return Err(MergeError::DuplicateIndex(response.index));
        }

        match response.status.as_str() {
            "ok" => {
                if response.code != 0 || !response.error.is_empty() {
                    return Err(MergeError::InconsistentSuccess {
                        index: response.index,
                        code: response.code,
                        error: response.error,
                    });
                }
            }
            // PowerShell 当前发出 error；兼容 fail 作为同义失败状态。
            "error" | "fail" => {}
            _ => {
                return Err(MergeError::UnknownStatus {
                    index: response.index,
                    status: response.status,
                });
            }
        }

        let index = response.index;
        slots[index] = Some(response);
        received += 1;
    }

    if received == 0 && expected_count != 0 {
        return Err(MergeError::EmptyOutput);
    }

    let mut results = Vec::with_capacity(expected_count);
    let mut missing = Vec::new();
    for (index, slot) in slots.into_iter().enumerate() {
        match slot {
            Some(response) => results.push(response.status == "ok"),
            None => missing.push(index),
        }
    }
    if !missing.is_empty() {
        return Err(MergeError::MissingIndices(missing));
    }
    Ok(results)
}

/// 固定 PowerShell 脚本。不得把 Rust 侧路径通过 format! 注入这里。
pub(crate) fn powershell_recycle_batch_script() -> &'static str {
    r#"$ErrorActionPreference = 'Stop'
$utf8 = New-Object -TypeName System.Text.UTF8Encoding -ArgumentList $false
[Console]::OutputEncoding = $utf8
$outputWriter = [System.IO.StreamWriter]::new([Console]::OpenStandardOutput(), $utf8)
$outputWriter.AutoFlush = $true
$inputStream = [Console]::OpenStandardInput()
$reader = [System.IO.StreamReader]::new($inputStream, $utf8)
try {
  $requestJson = $reader.ReadToEnd()
} finally {
  $reader.Dispose()
}
if ([string]::IsNullOrEmpty($requestJson)) {
  [Console]::Error.WriteLine('missing JSON request on stdin')
  exit 2
}
try {
  $request = $requestJson | ConvertFrom-Json
} catch {
  [Console]::Error.WriteLine('invalid JSON request')
  exit 2
}
$items = @($request.items)
if ($request.protocol -ne 1 -or $null -eq $request.items -or $request.count -ne $items.Count) {
  [Console]::Error.WriteLine('unsupported or inconsistent request envelope')
  exit 2
}

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public class MacleanRecycle {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  private struct SHFILEOPSTRUCT {
    public IntPtr hwnd; public uint wFunc; public IntPtr pFrom; public IntPtr pTo;
    public ushort fFlags;
    [MarshalAs(UnmanagedType.Bool)] public bool fAnyOperationsAborted;
    public IntPtr hNameMappings; public IntPtr lpszProgressTitle;
  }
  [DllImport("shell32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
  private static extern int SHFileOperation(ref SHFILEOPSTRUCT op);

  public static int Recycle(string path, ushort flags, out bool aborted) {
    if (string.IsNullOrEmpty(path)) throw new ArgumentException("empty path");
    if (path.IndexOf('\0') >= 0) throw new ArgumentException("NUL in path");

    SHFILEOPSTRUCT op = new SHFILEOPSTRUCT();
    op.wFunc = 3; // FO_DELETE
    op.fFlags = flags;
    int charCount = path.Length;
    // 路径字符 + 列表双 NUL + 额外终止 NUL，全部显式写入，避免封送器
    // 在第一个内嵌 NUL 处截断。按 UTF-16 分配，路径不会经过 ANSI 代码页。
    IntPtr buffer = Marshal.AllocHGlobal((charCount + 3) * 2);
    try {
      char[] source = path.ToCharArray();
      Marshal.Copy(source, 0, buffer, charCount);
      int offset = charCount * 2;
      Marshal.WriteInt16(buffer, offset, (short)0);
      Marshal.WriteInt16(buffer, offset + 2, (short)0);
      Marshal.WriteInt16(buffer, offset + 4, (short)0);
      op.pFrom = buffer;
      int rc = SHFileOperation(ref op);
      aborted = op.fAnyOperationsAborted;
      return rc;
    } finally {
      Marshal.FreeHGlobal(buffer);
    }
  }
}
'@
$FOF_SILENT = 0x4
$FOF_NOCONFIRMATION = 0x10
$FOF_ALLOWUNDO = 0x40
$FOF_NOERRORUI = 0x400
# 无法送入回收站而将永久销毁时警告；部分覆盖 NOCONFIRMATION，避免静默 nuke。
$FOF_WANTNUKEWARNING = 0x4000
$flags = $FOF_ALLOWUNDO -bor $FOF_NOCONFIRMATION -bor $FOF_SILENT -bor $FOF_NOERRORUI -bor $FOF_WANTNUKEWARNING

function Write-RecycleResult([int]$index, [string]$status, [string]$errorMessage, [int]$code) {
  $result = [pscustomobject][ordered]@{
    index = $index
    status = $status
    error = $errorMessage
    code = $code
  }
  $json = $result | ConvertTo-Json -Compress -Depth 3
  $outputWriter.WriteLine($json)
  $outputWriter.Flush()
}

foreach ($item in $items) {
  $index = [int]$item.index
  $code = 0
  $errorMessage = ''
  $status = 'error'
  try {
    $p = [string]$item.path
    if ([string]::IsNullOrEmpty($p)) {
      throw 'empty path'
    }
    if ($p.IndexOf([char]0) -ge 0) {
      throw 'NUL in path'
    }
    $isDriveAbsolute = $p.Length -ge 3 -and
      (($p[0] -ge 'A' -and $p[0] -le 'Z') -or ($p[0] -ge 'a' -and $p[0] -le 'z')) -and
      $p[1] -eq ':' -and ($p[2] -eq '\' -or $p[2] -eq '/')
    if (-not $isDriveAbsolute -and -not $p.StartsWith('\\')) {
      throw 'recycle requires a fully qualified drive or UNC path'
    }
    if ($p.Split([char[]]@('\', '/')) -contains '..') {
      throw 'path traversal component is not allowed'
    }
    # 操作前再拒绝 reparse point；不存在/无权限/长路径不受支持时逐项失败，
    # 绝不跟随 junction，也绝不降级为永久删除。
    $attributes = [System.IO.File]::GetAttributes($p)
    if (($attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
      throw 'reparse point is not allowed'
    }

    $aborted = $false
    $rc = [MacleanRecycle]::Recycle($p, [uint16]$flags, [ref]$aborted)
    $code = [int]$rc
    if ($rc -eq 0 -and -not $aborted) {
      $status = 'ok'
      $errorMessage = ''
    } elseif ($aborted) {
      $errorMessage = 'operation aborted'
    } else {
      $errorMessage = 'SHFileOperation failed'
    }
  } catch {
    $status = 'error'
    if ($code -eq 0) { $code = 1 }
    $errorMessage = $_.Exception.Message
  }
  Write-RecycleResult $index $status $errorMessage $code
}
"#
}

// ============================ Windows 进程执行 ============================

#[cfg(target_os = "windows")]
mod windows_process {
    use super::*;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) struct ProcessOutcome {
        pub exit_code: Option<i32>,
        pub timed_out: bool,
        pub stdout: Vec<u8>,
        pub stderr: Vec<u8>,
        pub stdin_ok: bool,
        pub spawn_error: Option<String>,
    }

    fn prepare_path(path: &str) -> Result<(), String> {
        validate_path_shape(path)?;
        let original = std::path::Path::new(path);

        // 长路径前缀只用于元数据预检，不无条件改写交给 shell 的普通路径。
        // SHFileOperation 对 \\?\ 与超长路径的支持需 Windows CI 验证。
        let extended = crate::platform::windows_long_path(path);
        let metadata = std::fs::symlink_metadata(original)
            .or_else(|_| std::fs::symlink_metadata(std::path::Path::new(&extended)))
            .map_err(|error| format!("无法读取路径元数据: {error}"))?;

        use std::os::windows::fs::MetadataExt;
        if metadata.file_type().is_symlink()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err("拒绝符号链接/reparse point".to_string());
        }
        Ok(())
    }

    fn read_pipe<T: Read + Send + 'static>(mut pipe: T) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    fn join_reader(handle: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
        // 超时 kill 后若孙进程仍持有管道，不无限等待；缺失输出会按协议失败。
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(handle.join().ok());
        });
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Some(bytes)) => bytes,
            _ => Vec::new(),
        }
    }

    fn join_stdin_writer(handle: std::thread::JoinHandle<bool>) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(handle.join().unwrap_or(false));
        });
        rx.recv_timeout(Duration::from_millis(500)).unwrap_or(false)
    }

    pub(super) fn run(command: &RecycleCommand, timeout: Duration) -> ProcessOutcome {
        use std::os::windows::process::CommandExt;

        let mut child = match Command::new(command.program)
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                return ProcessOutcome {
                    exit_code: None,
                    timed_out: false,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdin_ok: false,
                    spawn_error: Some(error.to_string()),
                };
            }
        };

        let stdout_pipe = child.stdout.take().expect("piped stdout");
        let stderr_pipe = child.stderr.take().expect("piped stderr");
        let stdout_reader = read_pipe(stdout_pipe);
        let stderr_reader = read_pipe(stderr_pipe);

        let stdin = child.stdin.take();
        let payload = command.stdin_json.clone();
        let stdin_writer = std::thread::spawn(move || {
            use std::io::Write;
            let Some(mut stdin) = stdin else {
                return false;
            };
            let written = stdin
                .write_all(payload.as_bytes())
                .and_then(|_| stdin.flush());
            drop(stdin);
            written.is_ok()
        });

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let exit_code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        // 正常情况下请求很小、写入会立即结束；超时/异常时不能因管道阻塞
        // 无限等待写入线程。无法确认 stdin 完整写入会让整批保持失败。
        let stdin_ok = join_stdin_writer(stdin_writer);
        let stdout = join_reader(stdout_reader);
        let stderr = join_reader(stderr_reader);
        ProcessOutcome {
            exit_code,
            timed_out,
            stdout,
            stderr,
            stdin_ok,
            spawn_error: None,
        }
    }

    pub(super) fn recycle_many(paths: &[String], timeout: Duration) -> Vec<bool> {
        let mut results = vec![false; paths.len()];
        let mut eligible = Vec::new();

        // 预检失败的项保留 false，也不进入请求；其余项使用连续请求 index。
        for (original_index, path) in paths.iter().enumerate() {
            match prepare_path(path) {
                Ok(()) => eligible.push((original_index, path.clone())),
                Err(reason) => crate::logger::warn(&format!(
                    "移入回收站前置检查失败，保留文件: {path}（{reason}）"
                )),
            }
        }
        if eligible.is_empty() {
            return results;
        }

        let request_paths = eligible
            .iter()
            .map(|(_, path)| path.clone())
            .collect::<Vec<_>>();
        let command = match build_command(&request_paths) {
            Ok(command) => command,
            Err(error) => {
                crate::logger::warn(&format!("序列化回收站请求失败，全部保留: {error}"));
                return results;
            }
        };
        let process = run(&command, timeout);
        if let Some(error) = process.spawn_error {
            crate::logger::warn(&format!("启动 PowerShell 回收站进程失败: {error}"));
            return results;
        }
        if !process.stdin_ok && !process.timed_out {
            crate::logger::warn("写入回收站 JSON 请求到 PowerShell stdin 失败");
            return results;
        }

        let stdout = match std::str::from_utf8(&process.stdout) {
            Ok(stdout) => stdout,
            Err(error) => {
                crate::logger::warn(&format!("回收站输出不是 UTF-8，整批不予确认: {error}"));
                return results;
            }
        };

        match merge_output(
            request_paths.len(),
            process.exit_code,
            process.timed_out,
            stdout,
        ) {
            Ok(item_results) => {
                for ((original_index, _), ok) in eligible.iter().zip(item_results) {
                    results[*original_index] = ok;
                }
            }
            Err(error) => {
                crate::logger::warn(&format!(
                    "回收站结果协议校验失败，整批不确认成功且不做永久删除兜底；部分项可能已处理，重试前必须重新检查存在性: {error}; stderr={}",
                    String::from_utf8_lossy(&process.stderr)
                        .chars()
                        .take(2000)
                        .collect::<String>()
                ));
            }
        }
        results
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn recycle_many(paths: &[String]) -> Vec<bool> {
    windows_process::recycle_many(paths, crate::exec::command_timeout())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_line(index: usize) -> String {
        format!(r#"{{"index":{index},"status":"ok","error":"","code":0}}"#)
    }

    fn fail_line(index: usize, code: i32) -> String {
        format!(r#"{{"index":{index},"status":"error","error":"locked","code":{code}}}"#)
    }

    fn merge_ok(count: usize, output: &str) -> Result<Vec<bool>, MergeError> {
        merge_output(count, Some(0), false, output)
    }

    #[test]
    fn request_round_trips_special_duplicate_and_long_paths_with_indices() {
        let long = format!(r"C:\{}", "长目录_📦_".repeat(30));
        let paths = vec![
            r#"C:\Users\中文 空格\a'b"$`&;.txt"#.to_string(),
            r#"C:\Users\中文 空格\a'b"$`&;.txt"#.to_string(),
            long.clone(),
            r"\\server\share\目录\file.txt".to_string(),
        ];
        let json = encode_request(&paths).expect("JSON encode");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid request JSON");
        assert_eq!(value["protocol"], PROTOCOL_VERSION);
        assert_eq!(value["count"], 4);
        let items = value["items"].as_array().expect("items array");
        assert_eq!(items.len(), paths.len());
        for (index, (item, path)) in items.iter().zip(paths.iter()).enumerate() {
            assert_eq!(item["index"], index);
            assert_eq!(item["path"], *path);
        }
        assert!(long.len() > 260);
    }

    #[test]
    fn command_contains_no_user_path_in_script_or_args_and_carries_json_on_stdin() {
        let paths = vec![
            "C:\\Users\\中文 空格\\a\"$`&.txt".to_string(),
            "C:\\temp\\'quoted'; Remove-Item C:\\Windows".to_string(),
            "C:\\long\\📦.txt".to_string(),
        ];
        let command = build_command(&paths).expect("command");
        assert_eq!(command.program, "powershell");
        assert!(command.args.contains(&"-Command".to_string()));
        assert!(!command.args.iter().any(|arg| arg == "-EncodedCommand"));
        for path in &paths {
            assert!(
                !powershell_recycle_batch_script().contains(path),
                "用户路径不得进入固定 script: {path}"
            );
            assert!(
                !command.args.iter().any(|arg| arg.contains(path)),
                "用户路径不得进入命令行参数: {path}"
            );
        }
        let decoded: serde_json::Value =
            serde_json::from_str(&command.stdin_json).expect("stdin JSON");
        let decoded_paths = decoded["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["path"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(decoded_paths, paths);
    }

    #[test]
    fn merge_out_of_order_and_duplicate_paths_backfills_each_index() {
        let paths = vec![
            r"C:\dup\same.txt".to_string(),
            r"C:\dup\same.txt".to_string(),
        ];
        let request_json = encode_request(&paths).unwrap();
        let request: serde_json::Value = serde_json::from_str(&request_json).unwrap();
        assert_eq!(request["items"][0]["index"], 0);
        assert_eq!(request["items"][1]["index"], 1);

        // 响应乱序：index 1 成功，index 0 失败；重复路径也不能按字符串合并。
        let output = format!("{}\n{}\n", ok_line(1), fail_line(0, 32));
        assert_eq!(merge_ok(2, &output), Ok(vec![false, true]));

        let output = format!("{}\n{}\n{}\n", fail_line(2, 5), ok_line(0), ok_line(1));
        assert_eq!(merge_ok(3, &output), Ok(vec![true, true, false]));
    }

    #[test]
    fn merge_rejects_empty_output_and_missing_index() {
        assert_eq!(merge_ok(1, ""), Err(MergeError::EmptyOutput));
        assert_eq!(merge_ok(1, "  \n\r\n"), Err(MergeError::EmptyOutput));
        assert_eq!(
            merge_ok(2, &ok_line(0)),
            Err(MergeError::MissingIndices(vec![1]))
        );
    }

    #[test]
    fn merge_rejects_missing_fields_bad_json_and_unknown_status() {
        assert!(matches!(
            merge_ok(1, r#"{"index":0,"status":"ok","error":""}"#),
            Err(MergeError::InvalidJson { .. })
        ));
        assert!(matches!(
            merge_ok(1, r#"{"index":0,"status":"ok","code":0}"#),
            Err(MergeError::InvalidJson { .. })
        ));
        assert!(matches!(
            merge_ok(1, "not json\n"),
            Err(MergeError::InvalidJson { .. })
        ));
        assert!(matches!(
            merge_ok(1, r#"{"index":0,"status":"maybe","error":"","code":0}"#),
            Err(MergeError::UnknownStatus { .. })
        ));
    }

    #[test]
    fn merge_rejects_out_of_range_and_duplicate_indices() {
        assert_eq!(
            merge_ok(2, &ok_line(2)),
            Err(MergeError::IndexOutOfRange {
                index: 2,
                expected: 2
            })
        );
        let output = format!("{}\n{}\n{}\n", ok_line(0), ok_line(0), ok_line(1));
        assert_eq!(merge_ok(2, &output), Err(MergeError::DuplicateIndex(0)));
    }

    #[test]
    fn merge_rejects_forged_success_with_nonzero_code_or_error() {
        let forged_code = r#"{"index":0,"status":"ok","error":"","code":32}"#;
        assert_eq!(
            merge_ok(1, forged_code),
            Err(MergeError::InconsistentSuccess {
                index: 0,
                code: 32,
                error: String::new()
            })
        );
        let forged_error = r#"{"index":0,"status":"ok","error":"half done","code":0}"#;
        assert!(matches!(
            merge_ok(1, forged_error),
            Err(MergeError::InconsistentSuccess { .. })
        ));
    }

    #[test]
    fn merge_rejects_nonzero_exit_missing_status_and_timeout_even_with_success_lines() {
        let output = ok_line(0);
        assert_eq!(
            merge_output(1, Some(1), false, &output),
            Err(MergeError::ProcessExit(Some(1)))
        );
        assert_eq!(
            merge_output(1, None, false, &output),
            Err(MergeError::ProcessExit(None))
        );
        assert_eq!(
            merge_output(1, Some(0), true, &output),
            Err(MergeError::TimedOut)
        );
    }

    #[test]
    fn windows_path_shape_rejects_relative_drive_relative_and_control_paths() {
        for valid in [
            r"C:\temp\file.txt",
            r"C:/temp/中文 📦.txt",
            r"\\server\share\file.txt",
            r"\\?\C:\temp\long.txt",
            r"\\?\UNC\server\share\file.txt",
        ] {
            assert_eq!(validate_path_shape(valid), Ok(()), "应接受: {valid}");
        }
        for invalid in [
            "",
            "relative\\file.txt",
            r"C:relative.txt",
            r"\temp\rooted.txt",
            r"C:\temp\..\Windows\file.txt",
            r"\\server\share\..\file.txt",
            "C:\\temp\\bad\0name.txt",
            "C:\\temp\\bad\nname.txt",
        ] {
            assert!(validate_path_shape(invalid).is_err(), "应拒绝: {invalid:?}");
        }
    }

    #[test]
    fn script_keeps_shell_flags_double_nul_and_stdin_protocol() {
        let script = powershell_recycle_batch_script();
        assert!(script.contains("0x40"));
        assert!(script.contains("0x10"));
        assert!(script.contains("0x4"));
        assert!(script.contains("0x400"));
        assert!(script.contains("FOF_ALLOWUNDO"));
        assert!(script.contains("FOF_NOCONFIRMATION"));
        assert!(script.contains("$FOF_NOERRORUI = 0x400"));
        assert!(script.contains("$FOF_SILENT = 0x4"));
        assert!(script.contains("$FOF_WANTNUKEWARNING = 0x4000"));
        assert!(script.contains("$FOF_ALLOWUNDO = 0x40"));
        assert!(script.contains("$FOF_NOCONFIRMATION = 0x10"));
        assert!(script.contains("public IntPtr pFrom"));
        assert!(!script.contains("public string pFrom"));
        assert!(script.contains("Marshal.Copy(source, 0, buffer, charCount)"));
        assert!(script.contains("Marshal.WriteInt16(buffer, offset, (short)0)"));
        assert!(script.contains("Marshal.WriteInt16(buffer, offset + 2, (short)0)"));
        assert!(script.contains("Marshal.WriteInt16(buffer, offset + 4, (short)0)"));
        assert!(script.contains("SHFileOperation"));
        assert!(script.contains("[Console]::OpenStandardInput()"));
        assert!(script.contains("ConvertFrom-Json"));
        assert!(script.contains("ReparsePoint"));
        assert!(!script.contains("foreach ($p in $args)"));
        assert!(!script.contains("Remove-Item"));
    }
}
