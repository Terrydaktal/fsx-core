//! Byte comparison independent of open, symlink and cancellation policy.
use std::io::{self, Read};

pub fn fill_chunk(
    reader: &mut impl Read,
    buffer: &mut [u8],
    interrupted: &impl Fn() -> bool,
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        if interrupted() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "content comparison cancelled",
            ));
        }
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

pub fn streams_equal(
    source: &mut impl Read,
    destination: &mut impl Read,
    chunk: usize,
    interrupted: impl Fn() -> bool,
) -> io::Result<bool> {
    if chunk == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut source_buf = vec![0u8; chunk];
    let mut destination_buf = vec![0u8; chunk];
    loop {
        let source_read = fill_chunk(source, &mut source_buf, &interrupted)?;
        let destination_read = fill_chunk(destination, &mut destination_buf, &interrupted)?;
        if source_read != destination_read
            || source_buf[..source_read] != destination_buf[..destination_read]
        {
            return Ok(false);
        }
        if source_read == 0 {
            return Ok(true);
        }
    }
}
