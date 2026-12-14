//! RFC 9112 §7.1。只输出解码后的正文；不能把连接关闭当作结束标记。

use std::io::{BufRead, BufReader, Read};

const LINE_LIMIT: u64 = 8192;
const TRAILER_LIMIT: usize = 64 * 1024;

fn interrupted(e: std::io::Error) -> String {
    format!("读取分块响应中断：{e}")
}

fn line(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<(), String> {
    buf.clear();
    reader
        .take(LINE_LIMIT)
        .read_until(b'\n', buf)
        .map_err(interrupted)?;
    if !buf.ends_with(b"\r\n") {
        return Err("分块控制行不完整或过长".into());
    }
    buf.truncate(buf.len() - 2);
    if buf.iter().any(|&c| c.is_ascii_control() && c != b'\t') {
        return Err("分块控制行格式错误".into());
    }
    Ok(())
}

fn chunk_size(line: &[u8]) -> Result<u64, String> {
    // 扩展不参与长度计算；忽略未知扩展，拒绝带符号的数字和溢出。
    let number = match line.iter().position(|&b| b == b';') {
        Some(i) => line[..i].trim_ascii_end(),
        None => line,
    };
    if number.is_empty() || !number.iter().all(u8::is_ascii_hexdigit) {
        return Err("分块长度无效".into());
    }
    u64::from_str_radix(std::str::from_utf8(number).unwrap(), 16).map_err(|_| "分块长度过大".into())
}

fn trailers(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<(), String> {
    // 尾部字段不合并到响应头，也不作为续传凭据或校验结论。
    let mut remaining = TRAILER_LIMIT;
    loop {
        line(reader, buf)?;
        remaining = remaining.checked_sub(buf.len() + 2).ok_or("分块尾部过大")?;
        if buf.is_empty() {
            return Ok(());
        }
        let name = buf.split(|&b| b == b':').next().unwrap();
        if name.is_empty()
            || name.len() == buf.len()
            || !name
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
        {
            return Err("分块尾部格式错误".into());
        }
    }
}

pub fn decode(
    input: impl Read,
    expected: Option<u64>,
    mut consume: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut reader = BufReader::with_capacity(64 * 1024, input);
    let mut metadata = Vec::new();
    let mut offset = 0_u64;
    loop {
        line(&mut reader, &mut metadata)?;
        let size = chunk_size(&metadata)?;
        if size == 0 {
            trailers(&mut reader, &mut metadata)?;
            if offset == 0 || expected.is_some_and(|n| n != offset) {
                return Err("分块正文为空或长度与预期不符".into());
            }
            if !reader.buffer().is_empty() {
                return Err("分块响应结束后仍有多余数据".into());
            }
            return Ok(());
        }
        // 先检查整个块的边界，再写入固定窗口，不能按源站声明的大小分配内存。
        let end = offset
            .checked_add(size)
            .filter(|&n| n <= expected.unwrap_or(i64::MAX as u64))
            .ok_or("分块正文超过预期长度或文件大小限制")?;
        while offset < end {
            let bytes = reader.fill_buf().map_err(interrupted)?;
            if bytes.is_empty() {
                return Err("分块正文不完整".into());
            }
            let n = (end - offset).min(bytes.len() as u64) as usize;
            consume(offset, &bytes[..n])?;
            reader.consume(n);
            offset += n as u64;
        }
        let mut delimiter = [0; 2];
        reader.read_exact(&mut delimiter).map_err(interrupted)?;
        if &delimiter != b"\r\n" {
            return Err("分块结束标记无效".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decode;
    use std::io::Read;

    #[test]
    fn fragmented_lines_and_binary_data_preserve_exact_boundaries() {
        // 每次只交给解码器一个字节，包括 CRLF、扩展和尾部字段。
        struct Fragment<'a>(&'a [u8]);
        impl Read for Fragment<'_> {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(&mut dst[..1])
            }
        }
        let body = b"02 ;a=\"x;y\"\r\n\0\xff\r\na\r\n0123456789\r\n00\r\nX-Info: ok\r\n\r\n";
        let mut out = Vec::new();
        decode(Fragment(body), Some(12), |off, data| {
            assert_eq!(off as usize, out.len());
            out.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, b"\0\xff0123456789");
    }

    #[test]
    fn control_lines_and_length_never_drive_unbounded_allocation() {
        for body in [
            format!("1;note={}\r\na\r\n0\r\n\r\n", "x".repeat(8192)),
            format!("1\r\na\r\n0\r\n{}\r\n", "X-Note: abc\r\n".repeat(6000)),
            "10000000000000000\r\n".into(),
            "ffffffffffffffff\r\n".into(),
            "1\r\na\r\n0\r\n\r\nextra".into(),
        ] {
            assert!(decode(body.as_bytes(), None, |_, _| Ok(())).is_err());
        }
    }
}
