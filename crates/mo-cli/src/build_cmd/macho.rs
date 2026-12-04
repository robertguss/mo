use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const HEADER: usize = 32;
const SEGMENT_64: u32 = 0x19;
const NOTE: u32 = 0x31;
const NOTE_SIZE: usize = 40;
const OWNER: &[u8; 16] = b"MoBundle\0\0\0\0\0\0\0\0";
const PAGE: u64 = 16 * 1024;

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unsupported or malformed Apple Silicon Mach-O",
    )
}

fn read32(data: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        data.get(offset..offset + 4)
            .ok_or_else(malformed)?
            .try_into()
            .map_err(|_| malformed())?,
    ))
}

fn read64(data: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        data.get(offset..offset + 8)
            .ok_or_else(malformed)?
            .try_into()
            .map_err(|_| malformed())?,
    ))
}

fn write32(data: &mut [u8], offset: usize, value: u32) -> io::Result<()> {
    data.get_mut(offset..offset + 4)
        .ok_or_else(malformed)?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write64(data: &mut [u8], offset: usize, value: u64) -> io::Result<()> {
    data.get_mut(offset..offset + 8)
        .ok_or_else(malformed)?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

struct Command {
    id: u32,
    offset: usize,
    size: usize,
}

fn commands(data: &[u8]) -> io::Result<Vec<Command>> {
    if read32(data, 0)? != 0xfeedfacf || read32(data, 4)? != 0x0100000c {
        return Err(malformed());
    }
    let count = read32(data, 16)? as usize;
    let end = HEADER + read32(data, 20)? as usize;
    let data = data.get(..end).ok_or_else(malformed)?;
    if count > (end - HEADER) / 8 {
        return Err(malformed());
    }
    let mut out = Vec::with_capacity(count);
    let mut offset = HEADER;
    for _ in 0..count {
        let id = read32(data, offset)?;
        let size = read32(data, offset + 4)? as usize;
        if size < 8 || size > end - offset {
            return Err(malformed());
        }
        out.push(Command { id, offset, size });
        offset += size;
    }
    if offset != end {
        return Err(malformed());
    }
    Ok(out)
}

pub(super) fn bundle_end(file: &mut File) -> io::Result<Option<u64>> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0; HEADER];
    file.read_exact(&mut header)?;
    if read32(&header, 0)? != 0xfeedfacf || read32(&header, 4)? != 0x0100000c {
        return Ok(None);
    }
    let size = u64::from(read32(&header, 20)?);
    if size > mo_def::limits::MO_LIMIT_BUNDLE_BYTES {
        return Err(malformed());
    }
    let mut bytes = header.to_vec();
    file.take(size).read_to_end(&mut bytes)?;
    for command in commands(&bytes)? {
        let data = &bytes[command.offset..command.offset + command.size];
        if command.id == NOTE && data.get(8..24) == Some(OWNER) {
            return read64(data, 24)?
                .checked_add(read64(data, 32)?)
                .ok_or_else(malformed)
                .map(Some);
        }
    }
    Ok(None)
}

pub(super) fn insert(binary: &mut Vec<u8>, trailer: &[u8], payload: &[u8]) -> io::Result<()> {
    let commands = commands(binary)?;
    let link = commands
        .iter()
        .find(|command| {
            command.id == SEGMENT_64
                && binary.get(command.offset + 8..command.offset + 24)
                    == Some(b"__LINKEDIT\0\0\0\0\0\0")
        })
        .ok_or_else(malformed)?;
    let link_data = &binary[link.offset..link.offset + link.size];
    let old_link_file = read64(link_data, 40)?;
    let old_link_vm = read64(link_data, 24)?;
    let old_link_size = read64(link_data, 48)?;
    if old_link_file.checked_add(old_link_size) != Some(binary.len() as u64) {
        return Err(malformed());
    }
    let mut prev = None;
    let mut first_section = binary.len();
    for command in commands.iter().filter(|command| command.id == SEGMENT_64) {
        let segment = &binary[command.offset..command.offset + command.size];
        let file = read64(segment, 40)?;
        let vm = read64(segment, 24)?;
        if file < old_link_file
            && vm < old_link_vm
            && read64(segment, 48)? != 0
            && prev.is_none_or(|(_, previous_vm)| vm > previous_vm)
        {
            prev = Some((command, vm));
        }
        let sections = read32(segment, 64)? as usize;
        for section in 0..sections {
            let offset = read32(segment, 72 + section * 80 + 48)? as usize;
            if offset != 0 {
                first_section = first_section.min(offset);
            }
        }
    }
    let (previous, previous_vm) = prev.ok_or_else(malformed)?;
    let previous_data = &binary[previous.offset..previous.offset + previous.size];
    let previous_file = read64(previous_data, 40)?;
    let previous_mem = read64(previous_data, 32)?;
    let payload_at = old_link_file.max(
        previous_file
            .checked_add(previous_mem)
            .ok_or_else(malformed)?,
    );
    let data_size = payload.len() as u64 + trailer.len() as u64;
    let extension = (payload_at - old_link_file + data_size).div_ceil(PAGE) * PAGE;
    let new_link_file = old_link_file.checked_add(extension).ok_or_else(malformed)?;
    let new_link_vm = old_link_vm.checked_add(extension).ok_or_else(malformed)?;
    let previous_file_size = new_link_file - previous_file;
    let previous_vm_size = new_link_vm - previous_vm;
    let command_end = HEADER + read32(binary, 20)? as usize;
    if previous_file_size > previous_vm_size || command_end + NOTE_SIZE > first_section {
        return Err(malformed());
    }

    for command in &commands {
        let fields: &[usize] = match command.id {
            0x2 => &[8, 16],
            0xb => &[32, 40, 48, 56, 64, 72],
            0x22 | 0x80000022 => &[8, 16, 24, 32, 40],
            0x16 | 0x1d | 0x1e | 0x26 | 0x29 | 0x2b | 0x2e | 0x80000033 | 0x80000034 | 0x36 => &[8],
            _ => &[],
        };
        let data = &mut binary[command.offset..command.offset + command.size];
        for &field in fields {
            let offset = u64::from(read32(data, field)?);
            if offset >= old_link_file {
                let adjusted = u32::try_from(offset + extension).map_err(|_| malformed())?;
                write32(data, field, adjusted)?;
            }
        }
    }
    write64(binary, previous.offset + 32, previous_vm_size)?;
    write64(binary, previous.offset + 48, previous_file_size)?;
    write64(binary, link.offset + 24, new_link_vm)?;
    write64(binary, link.offset + 40, new_link_file)?;
    let count = read32(binary, 16)?;
    write32(binary, 16, count + 1)?;
    write32(binary, 20, (command_end + NOTE_SIZE - HEADER) as u32)?;
    let note = &mut binary[command_end..command_end + NOTE_SIZE];
    write32(note, 0, NOTE)?;
    write32(note, 4, NOTE_SIZE as u32)?;
    note[8..24].copy_from_slice(OWNER);
    write64(note, 24, payload_at)?;
    write64(note, 32, data_size)?;

    let link_bytes = binary.split_off(old_link_file as usize);
    binary.resize(payload_at as usize, 0);
    binary.extend_from_slice(payload);
    let start = binary.len();
    binary.extend_from_slice(trailer);
    write64(binary, start, payload_at)?;
    binary.resize(new_link_file as usize, 0);
    binary.extend_from_slice(&link_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_extends_data_and_relocates_linkedit() -> io::Result<()> {
        let mut data = vec![0; 0xc000 + 0x20];
        write32(&mut data, 0, 0xfeedfacf)?;
        write32(&mut data, 4, 0x0100000c)?;
        write32(&mut data, 16, 4)?;
        write32(&mut data, 20, 152 + 2 * 72 + 24)?;
        write32(&mut data, 32, SEGMENT_64)?;
        write32(&mut data, 36, 152)?;
        write64(&mut data, 32 + 24, 0x100000000)?;
        write64(&mut data, 32 + 32, 0x4000)?;
        write64(&mut data, 32 + 48, 0x4000)?;
        write32(&mut data, 32 + 64, 1)?;
        write32(&mut data, 32 + 72 + 48, 0x400)?;
        let previous = 32 + 152;
        write32(&mut data, previous, SEGMENT_64)?;
        write32(&mut data, previous + 4, 72)?;
        write64(&mut data, previous + 24, 0x100004000)?;
        write64(&mut data, previous + 32, 0x8000)?;
        write64(&mut data, previous + 40, 0x4000)?;
        write64(&mut data, previous + 48, 0x4000)?;
        let link = previous + 72;
        write32(&mut data, link, SEGMENT_64)?;
        write32(&mut data, link + 4, 72)?;
        data[link + 8..link + 24].copy_from_slice(b"__LINKEDIT\0\0\0\0\0\0");
        write64(&mut data, link + 24, 0x10000c000)?;
        write64(&mut data, link + 32, 0x4000)?;
        write64(&mut data, link + 40, 0xc000)?;
        write64(&mut data, link + 48, 0x20)?;
        let symtab = link + 72;
        write32(&mut data, symtab, 2)?;
        write32(&mut data, symtab + 4, 24)?;
        write32(&mut data, symtab + 8, 0xc000)?;
        write32(&mut data, symtab + 16, 0xc010)?;
        data[0xc000..0xc020].fill(7);
        let mut trailer = [0; 48];
        trailer[40..].copy_from_slice(b"MOBNDL01");
        insert(&mut data, &trailer, b"MOBN\x01test")?;
        assert_eq!(read64(&data, previous + 48)?, 0xc000);
        assert_eq!(read32(&data, symtab + 8)?, 0x10000);
        assert_eq!(read32(&data, symtab + 16)?, 0x10010);
        assert_eq!(&data[0x10000..], &[7; 32]);
        assert_eq!(&data[0xc000..0xc009], b"MOBN\x01test");
        let path = std::env::temp_dir().join(format!("mo-macho-test-{}", std::process::id()));
        std::fs::write(&path, data)?;
        let end = bundle_end(&mut File::open(&path)?);
        std::fs::remove_file(path)?;
        assert_eq!(end?, Some(0xc009 + 48));
        Ok(())
    }
}
