//! 运行 `cargo run --bin mmap_demo`。
//!
//! 演示使用 `memmap2` 进行内存映射文件 I/O（mmap）的常见用法：
//! 1. 只读映射（`Mmap::map`）
//! 2. 可写映射并原地修改刷盘（`MmapMut::map_mut` + `flush`）
//! 3. 按偏移和长度映射文件的局部区域（`MmapOptions::offset` / `len`）
//! 4. 匿名内存映射（`MmapOptions::map_anon`）

use std::{
    error::Error,
    fs::File,
    io::{self, Write},
};

use memmap2::{Mmap, MmapMut, MmapOptions};

/// 创建仅通过返回的句柄访问、关闭时自动清理的临时文件。
fn demo_file(initial_content: &[u8]) -> io::Result<File> {
    let mut file = tempfile::tempfile()?;
    file.write_all(initial_content)?;
    Ok(file)
}

/// 只读映射整个文件并返回 UTF-8 文本内容。
fn read_with_mmap(file: &File) -> Result<String, Box<dyn Error>> {
    // SAFETY: 调用方只传入 demo_file 创建的私有文件，且在映射释放前不会修改文件。
    let mmap = unsafe { Mmap::map(file)? };
    let text = std::str::from_utf8(&mmap)?;
    Ok(text.to_owned())
}

/// 可写映射文件，在指定偏移位置原地覆盖字节并刷盘。
fn overwrite_with_mmap(file: &mut File, offset: usize, replacement: &[u8]) -> io::Result<()> {
    // SAFETY: 调用方独占 demo_file 创建的私有文件，本函数返回前释放映射。
    let mut mmap = unsafe { MmapMut::map_mut(&*file)? };
    let destination = mmap
        .get_mut(offset..)
        .and_then(|tail| tail.get_mut(..replacement.len()))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "replacement exceeds file length",
            )
        })?;
    destination.copy_from_slice(replacement);
    mmap.flush()
}

/// 按偏移与长度映射文件的局部片段，适合大文件随机读取。
fn read_slice_with_mmap(file: &File, offset: u64, len: usize) -> Result<String, Box<dyn Error>> {
    let file_len = file.metadata()?.len();
    if offset > file_len || u64::try_from(len)? > file_len - offset {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "range exceeds file length").into(),
        );
    }
    if len == 0 {
        return Ok(String::new());
    }

    // SAFETY: 私有临时文件在映射期间不会被修改，且请求范围完全位于文件内。
    let mmap = unsafe { MmapOptions::new().offset(offset).len(len).map(file)? };
    let text = std::str::from_utf8(&mmap)?;
    Ok(text.to_owned())
}

/// 映射一块不关联磁盘文件的匿名内存并读写数据。
fn anonymous_mmap_roundtrip(payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut anon_map = MmapOptions::new().len(payload.len()).map_anon()?;
    anon_map.copy_from_slice(payload);
    Ok(anon_map.to_vec())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut file = demo_file(b"Hello, mmap in Rust!\nSecond line.\n")?;

    println!("\n1. 只读内存映射（Mmap::map）");
    let original = read_with_mmap(&file)?;
    println!("读取内容：{original:?}");

    println!("\n2. 可写内存映射并原地修改（MmapMut::map_mut + flush）");
    overwrite_with_mmap(&mut file, 7, b"MMAP")?;
    let updated = read_with_mmap(&file)?;
    println!("修改后内容：{updated:?}");

    println!("\n3. 局部偏移映射（MmapOptions::offset + len）");
    let partial = read_slice_with_mmap(&file, 7, 12)?;
    println!("offset=7, len=12 片段：{partial:?}");

    println!("\n4. 匿名内存映射（MmapOptions::map_anon）");
    let anon_bytes = anonymous_mmap_roundtrip(b"anonymous-memory-page")?;
    println!("匿名映射读回：{:?}", std::str::from_utf8(&anon_bytes)?);

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};

    use super::*;

    #[test]
    fn readonly_mmap_reads_file_content() {
        let file = demo_file(b"rust mmap readonly").unwrap();
        let content = read_with_mmap(&file).unwrap();
        assert_eq!(content, "rust mmap readonly");
    }

    #[test]
    fn mutable_mmap_persists_in_place_updates() {
        let mut file = demo_file(b"hello world").unwrap();
        overwrite_with_mmap(&mut file, 6, b"rust!").unwrap();

        let mut persisted = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut persisted).unwrap();
        assert_eq!(persisted, "hello rust!");
    }

    #[test]
    fn partial_mmap_reads_requested_range() {
        let file = demo_file(b"0123456789abcdef").unwrap();
        let slice = read_slice_with_mmap(&file, 10, 6).unwrap();
        assert_eq!(slice, "abcdef");
    }

    #[test]
    fn partial_mmap_rejects_out_of_bounds_ranges() {
        let file = demo_file(b"0123456789abcdef").unwrap();
        let error = read_slice_with_mmap(&file, 10, 7).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn anonymous_mmap_stores_and_returns_bytes() {
        let payload = b"zero-file-backed-memory";
        let result = anonymous_mmap_roundtrip(payload).unwrap();
        assert_eq!(result.as_slice(), payload);
    }
}
