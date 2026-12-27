// SPDX-License-Identifier: MPL-2.0

use ostd::mm::Fallible;

use super::VmReaderArray;
use crate::prelude::*;

/// A trait providing the ability to read a C string from the user space.
pub(crate) trait ReadCString {
    /// Reads bytes until the first nul byte and creates a C string.
    ///
    /// This method reads up to `max_len` bytes. The kernel must limit `max_len`
    /// to prevent unbounded heap allocation (i.e. it cannot be a value
    /// specified arbitrarily by the user space). If no nul terminator is found
    /// after exhausting the reader or reading out `max_len` bytes, this method
    /// will return `None`.
    fn read_cstring_until_nul(&mut self, max_len: usize) -> Result<Option<CString>>;

    /// Reads bytes until the first nul byte or the reader end, and creates a
    /// C string.
    ///
    /// This method reads up to `max_len` bytes. The kernel must limit `max_len`
    /// to prevent unbounded heap allocation (i.e. it cannot be a value
    /// specified arbitrarily by the user space). If no nul terminator is found
    /// after exhausting the reader or reading `max_len` bytes, this method will
    /// construct a C string with a nul byte appended.
    ///
    /// Depending on whether the nul byte is found in the reader, the number of
    /// bytes read may equal the length of the C string or the length of the C
    /// string plus one (i.e., the nul byte). To distinguish the two cases, this
    /// method also returns an integer representing the number of bytes read.
    fn read_cstring_until_end(&mut self, max_len: usize) -> Result<(CString, usize)>;
}

/// The recommended size for initial allocation.
///
/// This is used to optimize the allocated space for the most common case, in
/// which the user provides a short string.
const INIT_ALLOC_SIZE: usize = 128;

impl ReadCString for VmReader<'_, Fallible> {
    fn read_cstring_until_nul(&mut self, max_len: usize) -> Result<Option<CString>> {
        // This implementation is inspired by
        // the `do_strncpy_from_user` function in Linux kernel.
        // The original Linux implementation can be found at:
        // <https://elixir.bootlin.com/linux/v6.0.9/source/lib/strncpy_from_user.c#L28>

        let mut buffer: Vec<u8> = Vec::with_capacity(INIT_ALLOC_SIZE.min(max_len));

        if read_until_nul_byte(self, &mut buffer, max_len)? {
            return Ok(Some(CString::from_vec_with_nul(buffer).unwrap()));
        }

        Ok(None)
    }

    fn read_cstring_until_end(&mut self, max_len: usize) -> Result<(CString, usize)> {
        let mut buffer: Vec<u8> = Vec::with_capacity(INIT_ALLOC_SIZE.min(max_len));

        if read_until_nul_byte(self, &mut buffer, max_len)? {
            let buffer_len = buffer.len();
            return Ok((CString::from_vec_with_nul(buffer).unwrap(), buffer_len));
        }

        let buffer_len = buffer.len();
        Ok((CString::new(buffer).unwrap(), buffer_len))
    }
}

impl ReadCString for VmReaderArray<'_> {
    fn read_cstring_until_nul(&mut self, max_len: usize) -> Result<Option<CString>> {
        let mut buffer: Vec<u8> = Vec::with_capacity(INIT_ALLOC_SIZE.min(max_len));

        for reader in self.readers_mut() {
            if read_until_nul_byte(reader, &mut buffer, max_len)? {
                return Ok(Some(CString::from_vec_with_nul(buffer).unwrap()));
            }
        }

        Ok(None)
    }

    fn read_cstring_until_end(&mut self, max_len: usize) -> Result<(CString, usize)> {
        let mut buffer: Vec<u8> = Vec::with_capacity(INIT_ALLOC_SIZE.min(max_len));

        for reader in self.readers_mut() {
            if read_until_nul_byte(reader, &mut buffer, max_len)? {
                let buffer_len = buffer.len();
                return Ok((CString::from_vec_with_nul(buffer).unwrap(), buffer_len));
            }
        }

        let buffer_len = buffer.len();
        Ok((CString::new(buffer).unwrap(), buffer_len))
    }
}

/// Reads bytes from `reader` into `buffer` until a nul byte is found.
///
/// This method returns the following values:
/// 1. `Ok(true)`: If a nul byte is found in the reader;
/// 2. `Ok(false)`: If no nul byte is found and the `reader` is exhausted
///    or the `max_len` is reached;
/// 3. `Err(_)`: If an error occurs while reading from the `reader`.
fn read_until_nul_byte(
    reader: &mut VmReader,
    buffer: &mut Vec<u8>,
    max_len: usize,
) -> Result<bool> {
    let mut chunk = [0u8; 32];
    while buffer.len() < max_len && reader.has_remain() {
        // Never fault on the next page before checking this page for a terminator.
        let page_left = PAGE_SIZE - reader.cursor().addr() % PAGE_SIZE;
        let len = chunk.len().min(page_left).min(max_len - buffer.len());
        let mut writer = VmWriter::from(&mut chunk[..len]);
        let result = reader.clone().read_fallible(&mut writer);
        let copied = match result {
            Ok(n) | Err((_, n)) => n,
        };

        // Consume only the prefix through the NUL, even on a partial copy.
        let bytes = &chunk[..copied];
        if let Some(pos) = bytes.iter().position(|&b| b == 0) {
            reader.skip(pos + 1);
            buffer.extend_from_slice(&bytes[..=pos]);
            return Ok(true);
        }

        reader.skip(copied);
        buffer.extend_from_slice(bytes);
        result.map_err(|(err, _)| err)?;
    }

    Ok(false)
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::*;

    use super::*;
    use crate::util::MultiRead;

    fn init_buffer(cstrs: &[CString]) -> Vec<u8> {
        let mut buffer = vec![255u8; 100];

        let mut writer = VmWriter::from(buffer.as_mut_slice());

        for cstr in cstrs {
            writer.write(&mut VmReader::from(cstr.as_bytes_with_nul()));
        }

        buffer
    }

    #[ktest]
    fn read_multiple_cstring() {
        let strs = {
            let str1 = CString::new("hello").unwrap();
            let str2 = CString::new("world!").unwrap();
            vec![str1, str2]
        };

        let buffer = init_buffer(&strs);

        let mut reader = VmReader::from(buffer.as_slice()).to_fallible();
        let read_str1 = reader.read_cstring_until_nul(1024).unwrap();
        assert_eq!(read_str1.as_ref(), Some(&strs[0]));
        let read_str2 = reader.read_cstring_until_nul(1024).unwrap();
        assert_eq!(read_str2.as_ref(), Some(&strs[1]));

        assert_eq!(reader.read_cstring_until_nul(1024).unwrap(), None);
    }

    #[ktest]
    fn read_cstring_from_multiread() {
        let strs = {
            let str1 = CString::new("hello").unwrap();
            let str2 = CString::new("world!").unwrap();
            let str3 = CString::new("asterinas").unwrap();
            vec![str1, str2, str3]
        };

        let buffer = init_buffer(&strs);

        let mut readers = {
            let reader1 = VmReader::from(&buffer[0..20]).to_fallible();
            let reader2 = VmReader::from(&buffer[20..40]).to_fallible();
            let reader3 = VmReader::from(&buffer[40..60]).to_fallible();
            VmReaderArray::new(vec![reader1, reader2, reader3].into_boxed_slice())
        };

        let multiread = &mut readers as &mut dyn MultiRead;
        let read_str1 = multiread.read_cstring_until_nul(1024).unwrap();
        assert_eq!(read_str1.as_ref(), Some(&strs[0]));
        let read_str2 = multiread.read_cstring_until_nul(1024).unwrap();
        assert_eq!(read_str2.as_ref(), Some(&strs[1]));
        let read_str3 = multiread.read_cstring_until_nul(1024).unwrap();
        assert_eq!(read_str3.as_ref(), Some(&strs[2]));

        assert_eq!(multiread.read_cstring_until_nul(1024).unwrap(), None);
    }

    #[ktest]
    fn read_cstring_until_end() {
        let strs = {
            let str1 = CString::new("hello").unwrap();
            let str2 = CString::new("world!").unwrap();
            vec![str1, str2]
        };

        let buffer = init_buffer(&strs);

        let mut readers = {
            let reader1 = VmReader::from(&buffer[0..3]).to_fallible();
            let reader2 = VmReader::from(&buffer[3..10]).to_fallible();
            let reader3 = VmReader::from(&buffer[10..60]).to_fallible();
            VmReaderArray::new(vec![reader1, reader2, reader3].into_boxed_slice())
        };

        let multiread = &mut readers as &mut dyn MultiRead;
        let (read_str1, read_len1) = multiread.read_cstring_until_end(4).unwrap();
        assert_eq!(read_str1.as_bytes(), b"hell");
        assert_eq!(read_len1, 4);
        let (read_str2, read_len2) = multiread.read_cstring_until_end(4).unwrap();
        assert_eq!(read_str2.as_bytes(), b"o");
        assert_eq!(read_len2, 2);
        let (read_str3, read_len3) = multiread.read_cstring_until_end(6).unwrap();
        assert_eq!(read_str3.as_bytes(), b"world!");
        assert_eq!(read_len3, 6);
        let (read_str4, read_len4) = multiread.read_cstring_until_end(6).unwrap();
        assert_eq!(read_str4.as_bytes(), b"");
        assert_eq!(read_len4, 1);
    }
}
