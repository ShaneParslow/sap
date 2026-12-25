//! Reading a program's image: a static, position-independent ELF for this
//! machine, whose only relocations are relative ones. `Image::parse` checks
//! everything about it but its segments, which are checked as they are gone
//! through.

use core::iter::StepBy;
use core::ops::Range;

use elf::ElfBytes;
use elf::abi::{ET_DYN, PF_W, PF_X, PT_LOAD};
use elf::endian::LittleEndian;
use elf::relocation::Rela;
use elf::section::SectionHeader;
use elf::segment::ProgramHeader;
use sap_abi::{attr, rights};

use crate::{LOAD_BASE, LoadError, PAGE, arch};

/// The size of an address, which a relocation writes.
const WORD: usize = size_of::<usize>();

/// A program's image, to load at `LOAD_BASE`.
pub struct Image<'a> {
    bytes: &'a [u8],
    elf: ElfBytes<'a, LittleEndian>,
    /// The section with its relocations, if it has any.
    relocations: Option<SectionHeader>,
}

/// A segment to load. Addresses are relative to the load base.
pub struct Segment {
    start: usize,
    /// How much of it comes from the file, and from where; the rest is zero.
    file_size: usize,
    file_offset: usize,
    size: usize,
    /// The rights and attributes to map it with.
    pub granted: usize,
    pub attributes: usize,
}

impl Segment {
    /// The addresses of the pages it lies in.
    pub fn pages(&self) -> StepBy<Range<usize>> {
        let first = self.start & !(PAGE - 1);
        let end = (self.start + self.size).next_multiple_of(PAGE);
        (first..end).step_by(PAGE)
    }
}

impl<'a> Image<'a> {
    /// The image in `bytes`.
    pub fn parse(bytes: &'a [u8]) -> Result<Image<'a>, LoadError> {
        let bad = LoadError::BadImage;
        let elf = ElfBytes::<LittleEndian>::minimal_parse(bytes);
        let elf = elf.map_err(|_| bad("not an ELF file"))?;
        if elf.ehdr.e_machine != arch::MACHINE || elf.ehdr.e_type != ET_DYN {
            return Err(bad(
                "not a position-independent executable for this machine",
            ));
        }
        elf.segments().ok_or(bad("no program headers"))?;

        let headers = elf.section_headers_with_strtab();
        let (sections, strings) = headers.map_err(|_| bad("bad section headers"))?;
        let sections = sections.ok_or(bad("no sections"))?;
        let strings = strings.ok_or(bad("no section names"))?;
        let is_rela_dyn = |name: &str| name == ".rela.dyn";
        let relocations = sections
            .iter()
            .find(|header| strings.get(header.sh_name as usize).is_ok_and(is_rela_dyn));
        if let Some(header) = relocations {
            elf.section_data_as_relas(&header)
                .map_err(|_| bad("bad relocations"))?;
        }

        let image = Image {
            bytes,
            elf,
            relocations,
        };
        for relocation in image.relocations() {
            if relocation.r_type != arch::RELATIVE {
                return Err(bad("unsupported relocation"));
            }
            if relocation.r_offset % WORD as u64 != 0 {
                return Err(bad("misaligned relocation"));
            }
        }
        Ok(image)
    }

    /// Where the program starts, relative to the load base.
    pub fn entry(&self) -> usize {
        self.elf.ehdr.e_entry as usize
    }

    /// Its relocations, which `parse` checked.
    fn relocations(&self) -> impl Iterator<Item = Rela> {
        self.relocations
            .and_then(|header| self.elf.section_data_as_relas(&header).ok())
            .into_iter()
            .flatten()
    }

    /// Where its addresses end, relative to the load base.
    pub fn size(&self) -> Result<usize, LoadError> {
        self.segments().try_fold(0, |size, segment| {
            let segment = segment?;
            Ok(size.max(segment.start + segment.size))
        })
    }

    /// The segments to load, each checked against the file.
    pub fn segments(&self) -> impl Iterator<Item = Result<Segment, LoadError>> {
        let headers = self.elf.segments().into_iter().flatten();
        headers
            .filter(|header| header.p_type == PT_LOAD)
            .map(|header| self.segment(&header))
    }

    /// How many pages it takes.
    pub fn pages(&self) -> Result<usize, LoadError> {
        self.segments().map(|s| Ok(s?.pages().len())).sum()
    }

    fn segment(&self, header: &ProgramHeader) -> Result<Segment, LoadError> {
        let start = header.p_vaddr as usize;
        let size = header.p_memsz as usize;
        let file_offset = header.p_offset as usize;
        let file_size = header.p_filesz as usize;
        let writable = header.p_flags & PF_W != 0;
        let executable = header.p_flags & PF_X != 0;

        let bad = |why| Err(LoadError::BadImage(why));
        if writable && executable {
            return bad("writable and executable segment");
        }
        let file_end = file_offset.checked_add(file_size);
        if file_size > size || file_end.is_none_or(|end| end > self.bytes.len()) {
            return bad("segment outside the file");
        }
        if start.checked_add(size).is_none() {
            return bad("segment beyond the last address");
        }

        let mut granted = rights::READ;
        let mut attributes = 0;
        if writable {
            granted |= rights::WRITE;
            // Private to the process: it may keep capabilities there.
            attributes |= attr::CAPABILITIES;
        }
        if !executable {
            attributes |= attr::EXECUTE_NEVER;
        }
        Ok(Segment {
            start,
            file_size,
            file_offset,
            size,
            granted,
            attributes,
        })
    }

    /// Fill `bytes`, zeroes, with what `segment` has in the page at `page`,
    /// relocated.
    pub fn fill(&self, segment: &Segment, page: usize, bytes: &mut [u8; PAGE]) {
        // The part of the file that lands in this page.
        let from = segment.start.max(page);
        let to = (segment.start + segment.file_size).min(page + PAGE);
        if from < to {
            let offset = segment.file_offset + (from - segment.start);
            let part = &self.bytes[offset..offset + (to - from)];
            bytes[from - page..to - page].copy_from_slice(part);
        }

        // A relative relocation stores the load base + its addend.
        for relocation in self.relocations() {
            let at = relocation.r_offset as usize;
            if (page..page + PAGE).contains(&at) {
                let value = (LOAD_BASE as i64).wrapping_add(relocation.r_addend) as usize;
                bytes[at - page..at - page + WORD].copy_from_slice(&value.to_le_bytes());
            }
        }
    }
}
