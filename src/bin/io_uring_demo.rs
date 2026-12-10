//! 运行 `cargo run --bin io_uring_demo`（仅 Linux 5.6+ 支持）。
//!
//! 演示使用 `io-uring` crate 进行 Linux 异步 I/O 的常见流程：
//! 1. 提交 `NOP` 请求验证 Submission Queue / Completion Queue 闭环
//! 2. 使用 `opcode::Write` 异步写入临时文件
//! 3. 使用 `opcode::Read` 按偏移异步读取文件内容
//! 4. 一次 `submit_and_wait` 批量提交多个读请求并按 `user_data` 回收完成事件
//! 5. 使用 `Accept` / `Recv` / `Send` / `Close` 完成一次本地 TCP 回显状态机
//!
//! `as_raw_fd()` 取得监听 socket 的文件描述符，不转移所有权。`Accept` 成功后，CQE 的 `result`
//! 是新连接的 socket fd；它指向内核中的 socket，不是磁盘文件。`accept_token` 则是程序分配的
//! 请求编号：SQE 写入 `user_data`，内核在 CQE 中原样返回，程序据此从 `inflight` 找回操作。

use std::{error::Error, process::ExitCode};

#[cfg(any(target_os = "linux", test))]
use std::io;

#[cfg(any(target_os = "linux", test))]
fn decode_cqe_result(result: i32) -> io::Result<usize> {
    if result < 0 {
        let errno = result.checked_neg().unwrap_or(i32::MAX);
        return Err(io::Error::from_raw_os_error(errno));
    }
    Ok(result as usize)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::HashMap,
        error::Error,
        fs::File,
        io::{self, Read as _, Write as _},
        net::{Shutdown, TcpListener, TcpStream},
        os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        ptr, thread,
        time::Duration,
    };

    use io_uring::{IoUring, opcode, squeue, types};

    use super::decode_cqe_result;

    const USER_DATA_NOP: u64 = 1;
    const USER_DATA_WRITE: u64 = 2;
    const USER_DATA_READ: u64 = 3;
    const USER_DATA_BATCH_FIRST: u64 = 10;
    const USER_DATA_BATCH_SECOND: u64 = 11;

    /// 将一个 SQE 压入提交队列；调用方必须保证 SQE 引用的 fd 与缓冲区在对应 CQE 回收前持续有效。
    unsafe fn push_sqe(ring: &mut IoUring, entry: &squeue::Entry) -> io::Result<()> {
        // SAFETY: 调用方保证 entry 引用的资源生命周期覆盖内核异步执行阶段。
        unsafe { ring.submission().push(entry) }
            .map_err(|_| io::Error::other("io_uring submission queue is full"))
    }

    /// 等到本批请求全部完成才返回，且只用于这个独占 ring 的 CLI 示例。
    /// 等待系统调用失败不代表内核已停止访问缓冲区，因此未确认完成时不做栈展开，直接退出进程。
    /// 单个 I/O 请求的失败仍通过 CQE 的 `result` 正常返回给调用方。
    fn submit_and_collect<const COUNT: usize>(ring: &mut IoUring) -> [(u64, i32); COUNT] {
        let mut completions = [(0, 0); COUNT];
        let mut collected = 0;
        while collected < COUNT {
            let want = COUNT - collected;
            match ring.submit_and_wait(want) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = writeln!(io::stderr(), "io_uring submit_and_wait failed: {error}");
                    std::process::exit(1);
                }
            }

            for (slot, cqe) in completions[collected..].iter_mut().zip(ring.completion()) {
                *slot = (cqe.user_data(), cqe.result());
                collected += 1;
            }
        }
        completions
    }

    /// 1. 提交 NOP 测试 io_uring 环路是否正常工作。
    pub fn probe_nop(ring: &mut IoUring) -> io::Result<()> {
        let entry = opcode::Nop::new().build().user_data(USER_DATA_NOP);
        // SAFETY: NOP 不引用任何外部缓冲区或文件描述符。
        unsafe {
            push_sqe(ring, &entry)?;
        }

        let [(user_data, result)] = submit_and_collect(ring);
        if user_data != USER_DATA_NOP {
            return Err(io::Error::other(format!(
                "unexpected user_data: expected {USER_DATA_NOP}, got {user_data}"
            )));
        }
        decode_cqe_result(result)?;
        Ok(())
    }

    /// 2. 使用 io_uring 将整个字节切片写入文件指定偏移（处理短写）。
    pub fn write_all(ring: &mut IoUring, file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut written = 0;
        let fd = types::Fd(file.as_raw_fd());

        while written < data.len() {
            let remaining = &data[written..];
            let len = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            let write_offset = offset.checked_add(written as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "write offset overflow")
            })?;

            let entry = opcode::Write::new(fd, remaining.as_ptr(), len)
                .offset(write_offset)
                .build()
                .user_data(USER_DATA_WRITE);

            // SAFETY: file 与 remaining 在 submit_and_collect 返回前保持有效且地址不变。
            unsafe {
                push_sqe(ring, &entry)?;
            }

            let [(_, result)] = submit_and_collect(ring);
            let bytes = decode_cqe_result(result)?;
            if bytes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "io_uring write returned 0 bytes",
                ));
            }
            written += bytes;
        }

        Ok(())
    }

    /// 3. 使用 io_uring 从文件指定偏移读取最多 len 字节。
    pub fn read_at(
        ring: &mut IoUring,
        file: &File,
        offset: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0u8; len];
        let read_len = u32::try_from(buffer.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "read length exceeds u32::MAX")
        })?;

        let entry = opcode::Read::new(types::Fd(file.as_raw_fd()), buffer.as_mut_ptr(), read_len)
            .offset(offset)
            .build()
            .user_data(USER_DATA_READ);

        // SAFETY: file 与 buffer 在 submit_and_collect 返回前保持有效且不被重新分配。
        unsafe {
            push_sqe(ring, &entry)?;
        }

        let [(_, result)] = submit_and_collect(ring);
        let bytes = decode_cqe_result(result)?;
        buffer.truncate(bytes);
        Ok(buffer)
    }

    /// 4. 单次 submit_and_wait 批量提交两个不同偏移的读请求，并按 user_data 匹配结果。
    pub fn batch_read_two(
        ring: &mut IoUring,
        file: &File,
        first: (u64, usize),
        second: (u64, usize),
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let mut first_buf = vec![0u8; first.1];
        let mut second_buf = vec![0u8; second.1];

        let first_len = u32::try_from(first_buf.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "first read length too large")
        })?;
        let second_len = u32::try_from(second_buf.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "second read length too large")
        })?;

        let fd = types::Fd(file.as_raw_fd());
        let first_entry = opcode::Read::new(fd, first_buf.as_mut_ptr(), first_len)
            .offset(first.0)
            .build()
            .user_data(USER_DATA_BATCH_FIRST);
        let second_entry = opcode::Read::new(fd, second_buf.as_mut_ptr(), second_len)
            .offset(second.0)
            .build()
            .user_data(USER_DATA_BATCH_SECOND);

        // SAFETY: 使用 push_multiple 保证两条 SQE 要么全部入队要么全不入队；
        // file、first_buf 与 second_buf 均在两次 CQE 全部回收后才释放，且两个缓冲区互不重叠。
        unsafe {
            ring.submission()
                .push_multiple(&[first_entry, second_entry])
                .map_err(|_| {
                    io::Error::other("io_uring submission queue has insufficient space")
                })?;
        }

        let completions = submit_and_collect::<2>(ring);
        for (user_data, result) in completions {
            let bytes = decode_cqe_result(result)?;
            match user_data {
                USER_DATA_BATCH_FIRST => first_buf.truncate(bytes),
                USER_DATA_BATCH_SECOND => second_buf.truncate(bytes),
                other => {
                    return Err(io::Error::other(format!(
                        "unexpected batch user_data: {other}"
                    )));
                }
            }
        }

        Ok((first_buf, second_buf))
    }

    enum TcpOp {
        Accept,
        Recv {
            conn: OwnedFd,
            buf: Vec<u8>,
        },
        Send {
            conn: OwnedFd,
            buf: Vec<u8>,
            written: usize,
            len: usize,
        },
        Close,
    }

    /// 用 io_uring 驱动单次 TCP 回显连接：Accept -> Recv -> Send（含短写）-> EOF Close。
    fn serve_one_tcp_echo(ring: &mut IoUring, listener: &TcpListener) -> io::Result<usize> {
        let mut next_token: u64 = 100;
        let mut alloc_token = || {
            let token = next_token;
            next_token += 1;
            token
        };

        let mut inflight: HashMap<u64, TcpOp> = HashMap::with_capacity(1);
        let accept_token = alloc_token();
        let accept_entry = opcode::Accept::new(
            types::Fd(listener.as_raw_fd()),
            ptr::null_mut(),
            ptr::null_mut(),
        )
        .build()
        .user_data(accept_token);

        // SAFETY: listener 在整个 serve_one_tcp_echo 期间保持有效，addr/addrlen 为空指针。
        unsafe {
            push_sqe(ring, &accept_entry)?;
        }
        inflight.insert(accept_token, TcpOp::Accept);

        let mut total_echoed = 0;
        while !inflight.is_empty() {
            let completions = submit_and_collect::<1>(ring);
            for (user_data, result) in completions {
                let op = inflight.remove(&user_data).ok_or_else(|| {
                    io::Error::other(format!("unexpected tcp user_data: {user_data}"))
                })?;

                match op {
                    TcpOp::Accept => {
                        decode_cqe_result(result)?;
                        // SAFETY: result >= 0 是内核刚刚通过 accept 分配的新连接 fd。
                        let conn = unsafe { OwnedFd::from_raw_fd(result) };
                        let mut buf = vec![0u8; 1024];
                        let recv_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
                        let recv_token = alloc_token();
                        let recv_entry = opcode::Recv::new(
                            types::Fd(conn.as_raw_fd()),
                            buf.as_mut_ptr(),
                            recv_len,
                        )
                        .build()
                        .user_data(recv_token);

                        // SAFETY: conn 与 buf 移入 inflight，在对应 CQE 回收前保持有效且不重新分配。
                        unsafe {
                            push_sqe(ring, &recv_entry)?;
                        }
                        inflight.insert(recv_token, TcpOp::Recv { conn, buf });
                    }
                    TcpOp::Recv { conn, buf } => {
                        let bytes = decode_cqe_result(result)?;
                        if bytes == 0 {
                            let close_token = alloc_token();
                            let raw_fd = conn.into_raw_fd();
                            let close_entry = opcode::Close::new(types::Fd(raw_fd))
                                .build()
                                .user_data(close_token);

                            // SAFETY: 已通过 into_raw_fd 将关闭责任移交给内核 Close 请求。
                            let push_result = unsafe { push_sqe(ring, &close_entry) };
                            if let Err(error) = push_result {
                                // SAFETY: SQE 未入队，恢复 OwnedFd 以确保 fd 被及时关闭。
                                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                                return Err(error);
                            }
                            inflight.insert(close_token, TcpOp::Close);
                        } else {
                            let send_len = u32::try_from(bytes).unwrap_or(u32::MAX);
                            let send_token = alloc_token();
                            let send_entry = opcode::Send::new(
                                types::Fd(conn.as_raw_fd()),
                                buf.as_ptr(),
                                send_len,
                            )
                            .build()
                            .user_data(send_token);

                            // SAFETY: conn 与 buf 移入 inflight，在对应 CQE 回收前保持有效且地址不变。
                            unsafe {
                                push_sqe(ring, &send_entry)?;
                            }
                            inflight.insert(
                                send_token,
                                TcpOp::Send {
                                    conn,
                                    buf,
                                    written: 0,
                                    len: bytes,
                                },
                            );
                        }
                    }
                    TcpOp::Send {
                        conn,
                        mut buf,
                        written,
                        len,
                    } => {
                        let bytes = decode_cqe_result(result)?;
                        if bytes == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "io_uring tcp send returned 0 bytes",
                            ));
                        }

                        let total_written = written + bytes;
                        total_echoed += bytes;
                        if total_written < len {
                            let remaining = &buf[total_written..len];
                            let send_len = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
                            let send_token = alloc_token();
                            let send_entry = opcode::Send::new(
                                types::Fd(conn.as_raw_fd()),
                                remaining.as_ptr(),
                                send_len,
                            )
                            .build()
                            .user_data(send_token);

                            // SAFETY: conn 与 buf 移入 inflight，在对应 CQE 回收前保持有效。
                            unsafe {
                                push_sqe(ring, &send_entry)?;
                            }
                            inflight.insert(
                                send_token,
                                TcpOp::Send {
                                    conn,
                                    buf,
                                    written: total_written,
                                    len,
                                },
                            );
                        } else {
                            let recv_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
                            let recv_token = alloc_token();
                            let recv_entry = opcode::Recv::new(
                                types::Fd(conn.as_raw_fd()),
                                buf.as_mut_ptr(),
                                recv_len,
                            )
                            .build()
                            .user_data(recv_token);

                            // SAFETY: conn 与 buf 移入 inflight，在对应 CQE 回收前保持有效。
                            unsafe {
                                push_sqe(ring, &recv_entry)?;
                            }
                            inflight.insert(recv_token, TcpOp::Recv { conn, buf });
                        }
                    }
                    TcpOp::Close => {
                        decode_cqe_result(result)?;
                    }
                }
            }
        }

        Ok(total_echoed)
    }

    /// 5. 启动本地 TCP 监听并在后台发起客户端连接，演示完整的 io_uring TCP 回显闭环。
    pub fn tcp_echo_roundtrip(ring: &mut IoUring, message: &[u8]) -> io::Result<Vec<u8>> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        let payload = message.to_vec();

        let client = thread::spawn(move || -> io::Result<Vec<u8>> {
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            stream.write_all(&payload)?;
            stream.shutdown(Shutdown::Write)?;

            let mut echoed = Vec::new();
            stream.read_to_end(&mut echoed)?;
            Ok(echoed)
        });

        let server_result = serve_one_tcp_echo(ring, &listener);
        drop(listener);

        let client_result = client
            .join()
            .map_err(|_| io::Error::other("tcp echo client thread panicked"))?;

        let echoed_bytes = server_result?;
        let echoed = client_result?;
        if echoed_bytes != echoed.len() {
            return Err(io::Error::other(format!(
                "tcp echo byte count mismatch: server echoed {echoed_bytes}, client received {}",
                echoed.len()
            )));
        }
        Ok(echoed)
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let mut ring = IoUring::new(8)?;
        let file = tempfile::tempfile()?;
        let payload = b"hello, io_uring in rust!\n";

        probe_nop(&mut ring)?;
        println!("1. NOP 探测成功：io_uring 环路可用");

        write_all(&mut ring, &file, 0, payload)?;
        println!("2. 异步写入完成：{} 字节", payload.len());

        let content = read_at(&mut ring, &file, 0, payload.len())?;
        println!(
            "3. 异步读取整文件：{}",
            String::from_utf8(content)?.trim_end()
        );

        let (head, tail) = batch_read_two(&mut ring, &file, (0, 5), (7, 8))?;
        println!(
            "4. 批量读取结果：slice1={:?}, slice2={:?}",
            String::from_utf8(head)?,
            String::from_utf8(tail)?
        );

        let echoed = tcp_echo_roundtrip(&mut ring, b"hello, tcp over io_uring!")?;
        println!("5. TCP 异步回显结果：{:?}", String::from_utf8(echoed)?);

        Ok(())
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "linux")]
    {
        linux::run()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!(
            "当前系统是 {}，不支持 Linux 专属的 io_uring 接口。\n\
             请在 Linux（内核 5.6+）或 Linux 容器中运行：\n\
               docker run --rm --security-opt seccomp=unconfined -v \"$PWD\":/work -w /work rust:latest cargo run --bin io_uring_demo",
            std::env::consts::OS
        )
        .into())
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_cqe_result_values() {
        assert_eq!(decode_cqe_result(0).unwrap(), 0);
        assert_eq!(decode_cqe_result(42).unwrap(), 42);

        let error = decode_cqe_result(-22).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(22));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn io_uring_write_read_and_batch_roundtrip() {
        let mut ring = io_uring::IoUring::new(8).expect("create io_uring");
        let file = tempfile::tempfile().expect("create temp file");
        let payload = b"hello, io_uring in rust!";

        linux::probe_nop(&mut ring).expect("nop");
        linux::write_all(&mut ring, &file, 0, payload).expect("write");

        let read_back = linux::read_at(&mut ring, &file, 0, payload.len()).expect("read");
        assert_eq!(read_back, payload);

        let (first, second) =
            linux::batch_read_two(&mut ring, &file, (0, 5), (7, 8)).expect("batch read");
        assert_eq!(first, b"hello");
        assert_eq!(second, b"io_uring");

        let echoed =
            linux::tcp_echo_roundtrip(&mut ring, b"hello, tcp over io_uring!").expect("tcp echo");
        assert_eq!(echoed, b"hello, tcp over io_uring!");
    }
}
