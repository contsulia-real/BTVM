use btvm::core::{
    H, Trit, ZERO_PACKED_BYTE, decode_balanced_i64, encode_balanced_i64, pack_5trits,
    unpack_5trits, validate_trit,
};
use btvm::pkg_meta::{ContentHash, DynaNeed, PackageMeta, SemVer, VersionReq};

use super::{
    RelocKind, RelocTarget, SectionKind, StubKind, TLIB_MAGIC, TLIB_VERSION, TLIB_VERSION_V2,
    TlibArchive, TlibDynaImport, TlibError, TlibExport, TlibImport, TlibReloc, TlibSection,
    TlibStub,
};

struct PackedReader<'a> {
    bytes: &'a [u8],
    position: u128,
    block: [Trit; 5],
}

impl<'a> PackedReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            position: 0,
            block: [0; 5],
        }
    }

    fn remaining(&self) -> u128 {
        self.bytes.len() as u128 * 5 - self.position
    }

    fn require(&self, required_trits: u128) -> Result<(), TlibError> {
        let remaining_trits = self.remaining();
        if remaining_trits < required_trits {
            return Err(TlibError::UnexpectedEof {
                required_trits,
                remaining_trits,
            });
        }
        Ok(())
    }

    fn read_trit(&mut self) -> Result<Trit, TlibError> {
        let slot = (self.position % 5) as usize;
        if slot == 0 {
            self.require(1)?;
            let offset = (self.position / 5) as usize;
            let byte = self.bytes[offset];
            self.block =
                unpack_5trits(byte).map_err(|_| TlibError::InvalidPackedByte { offset, byte })?;
        }
        self.position += 1;
        Ok(self.block[slot])
    }

    fn read<const WIDTH: usize>(&mut self) -> Result<[Trit; WIDTH], TlibError> {
        let mut trits = [0; WIDTH];
        for trit in &mut trits {
            *trit = self.read_trit()?;
        }
        Ok(trits)
    }

    fn read_int<const WIDTH: usize>(&mut self) -> Result<i64, TlibError> {
        Ok(decode_balanced_i64(&self.read::<WIDTH>()?).expect("valid packed integer up to 27T"))
    }

    fn read_count<const WIDTH: usize>(&mut self, min_item_trits: u128) -> Result<usize, TlibError> {
        let n = self.read_int::<WIDTH>()?;
        let count = usize::try_from(n)
            .map_err(|_| TlibError::InvalidFormat(format!("negative count {n}")))?;
        self.require((count as u128).saturating_mul(min_item_trits))?;
        Ok(count)
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, TlibError> {
        let len = self.read_count::<27>(9)?;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let v = self.read_int::<9>()?;
            let byte = u8::try_from(v)
                .map_err(|_| TlibError::InvalidFormat(format!("byte value {v} out of range")))?;
            out.push(byte);
        }
        Ok(out)
    }

    fn read_string(&mut self) -> Result<String, TlibError> {
        let raw = self.read_bytes()?;
        String::from_utf8(raw).map_err(|e| TlibError::InvalidFormat(format!("invalid UTF-8: {e}")))
    }

    fn finish(self) -> Result<(), TlibError> {
        let used_bytes = self.position.div_ceil(5) as usize;
        if self.bytes.len() != used_bytes {
            return Err(TlibError::TrailingBytes {
                count: self.bytes.len() - used_bytes,
            });
        }
        let start = (self.position % 5) as usize;
        if start != 0
            && let Some(offset) = self.block[start..].iter().position(|&trit| trit != 0)
        {
            return Err(TlibError::NonzeroPadding {
                trit_offset: self.position + offset as u128,
            });
        }
        Ok(())
    }
}

struct PackedWriter {
    bytes: Vec<u8>,
    block: [Trit; 5],
    used: usize,
}

impl PackedWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            block: [0; 5],
            used: 0,
        }
    }

    fn write(&mut self, trits: &[Trit]) {
        for &trit in trits {
            debug_assert!(validate_trit(trit).is_ok());
            self.block[self.used] = trit;
            self.used += 1;
            if self.used == 5 {
                self.bytes.push(pack_5trits(self.block));
                self.block = [0; 5];
                self.used = 0;
            }
        }
    }

    fn write_int<const WIDTH: usize>(&mut self, value: i64, field: &str) -> Result<(), TlibError> {
        let trits = encode_balanced_i64(value, WIDTH).map_err(|_| {
            TlibError::InvalidFormat(format!("{field} value {value} overflows {WIDTH}T"))
        })?;
        self.write(&trits);
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TlibError> {
        let len = i64::try_from(bytes.len())
            .map_err(|_| TlibError::InvalidFormat("byte payload too large".into()))?;
        self.write_int::<27>(len, "byte_len")?;
        for &b in bytes {
            self.write_int::<9>(i64::from(b), "byte")?;
        }
        Ok(())
    }

    fn write_string(&mut self, s: &str) -> Result<(), TlibError> {
        self.write_bytes(s.as_bytes())
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 {
            self.bytes.push(pack_5trits(self.block));
        }
        self.bytes
    }
}

fn write_hash(w: &mut PackedWriter, hash: ContentHash) -> Result<(), TlibError> {
    for byte in hash.0 {
        w.write_int::<9>(i64::from(byte), "hash_byte")?;
    }
    Ok(())
}

fn read_hash(r: &mut PackedReader<'_>) -> Result<ContentHash, TlibError> {
    r.require(32 * 9)?;
    let mut out = [0u8; 32];
    for slot in &mut out {
        let v = r.read_int::<9>()?;
        *slot = u8::try_from(v)
            .map_err(|_| TlibError::InvalidFormat(format!("hash byte {v} out of range")))?;
    }
    Ok(ContentHash(out))
}

impl TlibArchive {
    /// Checks whether `bytes` begins with the 9-trit `TLIB_MAGIC` header.
    pub fn is_tlib_bytes(bytes: &[u8]) -> bool {
        if bytes.len() < 2 {
            return false;
        }
        let Ok(b0) = unpack_5trits(bytes[0]) else {
            return false;
        };
        let Ok(b1) = unpack_5trits(bytes[1]) else {
            return false;
        };
        let mut head = [0; 9];
        head[..5].copy_from_slice(&b0);
        head[5..9].copy_from_slice(&b1[..4]);
        head == TLIB_MAGIC
    }

    pub fn validate_dyna_tables(&self) -> Result<(), TlibError> {
        self.meta.validate().map_err(TlibError::InvalidFormat)?;
        if !self.dyna_imports.is_empty() && self.dyna_needs.is_empty() {
            return Err(TlibError::InvalidFormat(
                "dyna imports exist without any .dyna_need declarations".into(),
            ));
        }
        for (idx, need) in self.dyna_needs.iter().enumerate() {
            if need.name.is_empty() {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_need[{idx}] has an empty library name"
                )));
            }
            VersionReq::parse(&need.version_req).map_err(TlibError::InvalidFormat)?;
        }
        for imp in &self.dyna_imports {
            if imp.need_idx as usize >= self.dyna_needs.len() {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' references out-of-range need_idx {}",
                    imp.symbol, imp.need_idx
                )));
            }
            if imp.symbol.is_empty() {
                return Err(TlibError::InvalidFormat(
                    "dyna_import symbol cannot be empty".into(),
                ));
            }
            let Some(sec) = self.sections.get(imp.section as usize) else {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' references out-of-range section {}",
                    imp.symbol, imp.section
                )));
            };
            if sec.kind != SectionKind::Data {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' slot must reside in an RW data section",
                    imp.symbol
                )));
            }
            if imp.offset < 0 || i128::from(imp.offset) + 27 > i128::from(sec.memory_size) {
                return Err(TlibError::InvalidFormat(format!(
                    "dyna_import '{}' slot is out of bounds for section '{}'",
                    imp.symbol, sec.name
                )));
            }
        }
        Ok(())
    }

    /// Validates archive structure and encodes to pure 5T/Byte `.tlib` bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, TlibError> {
        self.validate_dyna_tables()?;
        let _ = ZERO_PACKED_BYTE;
        let version = self.format_version();
        let mut w = PackedWriter::new();
        w.write(&TLIB_MAGIC);
        w.write_int::<6>(version, "version")?;
        w.write_int::<12>(self.sections.len() as i64, "section_count")?;
        w.write_int::<12>(self.exports.len() as i64, "export_count")?;
        w.write_int::<15>(self.relocs.len() as i64, "reloc_count")?;
        w.write_int::<15>(self.stubs.len() as i64, "stub_count")?;
        w.write_int::<12>(self.imports.len() as i64, "import_count")?;
        if version == TLIB_VERSION_V2 {
            w.write_string(&self.meta.name)?;
            w.write_int::<27>(i64::from(self.meta.version.major), "pkg_major")?;
            w.write_int::<27>(i64::from(self.meta.version.minor), "pkg_minor")?;
            w.write_int::<27>(i64::from(self.meta.version.patch), "pkg_patch")?;
            write_hash(&mut w, self.meta.content_hash)?;
            w.write_int::<12>(self.dyna_needs.len() as i64, "dyna_need_count")?;
            for need in &self.dyna_needs {
                w.write_string(&need.name)?;
                w.write_string(&need.version_req)?;
                write_hash(&mut w, need.preferred_hash)?;
            }
            w.write_int::<15>(self.dyna_imports.len() as i64, "dyna_import_count")?;
            for imp in &self.dyna_imports {
                w.write_int::<12>(i64::from(imp.need_idx), "need_idx")?;
                w.write_string(&imp.symbol)?;
                w.write_int::<27>(imp.abi_fingerprint, "abi_fingerprint")?;
                w.write_int::<12>(i64::from(imp.section), "slot_section")?;
                w.write_int::<27>(imp.offset, "slot_offset")?;
            }
        }

        for sec in &self.sections {
            if sec.memory_size < 0 || sec.data.len() as i128 > i128::from(sec.memory_size) {
                return Err(TlibError::InvalidFormat(format!(
                    "section '{}' has invalid sizes (memory={}, init={})",
                    sec.name,
                    sec.memory_size,
                    sec.data.len()
                )));
            }
            if sec.kind == SectionKind::Bss && !sec.data.is_empty() {
                return Err(TlibError::InvalidFormat(format!(
                    "BSS section '{}' cannot have initialized data",
                    sec.name
                )));
            }
            w.write_string(&sec.name)?;
            let kind_tag = match sec.kind {
                SectionKind::Code => -1,
                SectionKind::RoData => 0,
                SectionKind::Data => 1,
                SectionKind::Bss => 2,
            };
            w.write_int::<3>(kind_tag, "section_kind")?;
            w.write_int::<27>(sec.memory_size, "memory_size")?;
            w.write_int::<27>(sec.data.len() as i64, "init_len")?;
            for &t in &sec.data {
                if validate_trit(t).is_err() {
                    return Err(TlibError::InvalidFormat(format!("invalid trit {t}")));
                }
            }
            w.write(&sec.data);
        }

        for exp in &self.exports {
            if exp.section as usize >= self.sections.len()
                || exp.offset < 0
                || exp.offset > self.sections[exp.section as usize].memory_size
            {
                return Err(TlibError::InvalidFormat(format!(
                    "export '{}' points out of section bounds",
                    exp.name
                )));
            }
            w.write_string(&exp.name)?;
            w.write_int::<12>(i64::from(exp.section), "export_section")?;
            w.write_int::<27>(exp.offset, "export_offset")?;
            w.write_int::<27>(exp.abi_fingerprint, "export_abi")?;
            w.write_bytes(&exp.metadata)?;
        }

        for imp in &self.imports {
            w.write_string(&imp.name)?;
            w.write_int::<27>(imp.abi_fingerprint, "import_abi")?;
        }

        for rel in &self.relocs {
            w.write_int::<12>(i64::from(rel.section), "reloc_section")?;
            w.write_int::<27>(rel.offset, "reloc_offset")?;
            let (tk, ti) = match rel.target {
                RelocTarget::Section(i) => (0, i),
                RelocTarget::Export(i) => (1, i),
                RelocTarget::Import(i) => (2, i),
            };
            w.write_int::<2>(tk, "reloc_target_kind")?;
            w.write_int::<15>(i64::from(ti), "reloc_target_idx")?;
            let rk = match rel.kind {
                RelocKind::Abs27 => 0,
                RelocKind::Abs9 => 1,
                RelocKind::Rel27 => 2,
                RelocKind::Rel9 => 3,
            };
            w.write_int::<3>(rk, "reloc_kind")?;
            w.write_int::<27>(rel.addend, "reloc_addend")?;
        }

        for stub in &self.stubs {
            w.write_int::<9>(stub.module_path.len() as i64, "stub_path_len")?;
            for seg in &stub.module_path {
                w.write_string(seg)?;
            }
            let sk = match stub.kind {
                StubKind::InterfaceHeader => 0,
                StubKind::GenericTemplate => 1,
            };
            w.write_int::<2>(sk, "stub_kind")?;
            w.write_string(&stub.content)?;
        }

        Ok(w.finish())
    }

    /// Decodes a pure 5T/Byte `.tlib` archive with strict header, budget, and padding validation.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TlibError> {
        let mut r = PackedReader::new(bytes);
        let magic = r.read::<9>()?;
        if magic != TLIB_MAGIC {
            return Err(TlibError::BadMagic);
        }
        let version = r.read_int::<6>()?;
        if version != TLIB_VERSION && version != TLIB_VERSION_V2 {
            return Err(TlibError::UnsupportedVersion(version));
        }
        let sec_count = r.read_count::<12>(84)?;
        let exp_count = r.read_count::<12>(93)?;
        let rel_count = r.read_count::<15>(86)?;
        let stub_count = r.read_count::<15>(38)?;
        let imp_count = r.read_count::<12>(54)?;
        let (meta, dyna_needs, dyna_imports) = if version == TLIB_VERSION_V2 {
            let name = r.read_string()?;
            let major = u32::try_from(r.read_int::<27>()?)
                .map_err(|_| TlibError::InvalidFormat("negative pkg_major".into()))?;
            let minor = u32::try_from(r.read_int::<27>()?)
                .map_err(|_| TlibError::InvalidFormat("negative pkg_minor".into()))?;
            let patch = u32::try_from(r.read_int::<27>()?)
                .map_err(|_| TlibError::InvalidFormat("negative pkg_patch".into()))?;
            let content_hash = read_hash(&mut r)?;
            let meta = PackageMeta::new(name, SemVer::new(major, minor, patch), content_hash);

            let need_count = r.read_count::<12>(27)?;
            let mut dyna_needs = Vec::with_capacity(need_count);
            for _ in 0..need_count {
                let dep_name = r.read_string()?;
                let version_req = r.read_string()?;
                VersionReq::parse(&version_req).map_err(TlibError::InvalidFormat)?;
                let preferred_hash = read_hash(&mut r)?;
                dyna_needs.push(DynaNeed {
                    name: dep_name,
                    version_req,
                    preferred_hash,
                });
            }

            let d_imp_count = r.read_count::<15>(84)?;
            let mut dyna_imports = Vec::with_capacity(d_imp_count);
            for _ in 0..d_imp_count {
                let need_idx = u32::try_from(r.read_int::<12>()?)
                    .map_err(|_| TlibError::InvalidFormat("negative dyna need_idx".into()))?;
                let symbol = r.read_string()?;
                let abi_fingerprint = r.read_int::<27>()?;
                let section = u32::try_from(r.read_int::<12>()?)
                    .map_err(|_| TlibError::InvalidFormat("negative dyna slot section".into()))?;
                let offset = r.read_int::<27>()?;
                dyna_imports.push(TlibDynaImport {
                    need_idx,
                    symbol,
                    abi_fingerprint,
                    section,
                    offset,
                });
            }
            (meta, dyna_needs, dyna_imports)
        } else {
            (PackageMeta::default_unnamed(), Vec::new(), Vec::new())
        };

        let mut sections = Vec::with_capacity(sec_count);
        for _ in 0..sec_count {
            let name = r.read_string()?;
            let kind = match r.read_int::<3>()? {
                -1 => SectionKind::Code,
                0 => SectionKind::RoData,
                1 => SectionKind::Data,
                2 => SectionKind::Bss,
                other => {
                    return Err(TlibError::InvalidFormat(format!(
                        "unknown section kind tag {other}"
                    )));
                }
            };
            let memory_size = r.read_int::<27>()?;
            if !(0..=H).contains(&memory_size) {
                return Err(TlibError::InvalidFormat(format!(
                    "invalid section memory size {memory_size}"
                )));
            }
            let init_len = r.read_count::<27>(1)?;
            if init_len as i128 > i128::from(memory_size) {
                return Err(TlibError::InvalidFormat(
                    "initialized section data exceeds memory size".into(),
                ));
            }
            if kind == SectionKind::Bss && init_len != 0 {
                return Err(TlibError::InvalidFormat(
                    "BSS section cannot contain initialized data".into(),
                ));
            }
            let mut data = Vec::with_capacity(init_len);
            for _ in 0..init_len {
                data.push(r.read_trit()?);
            }
            sections.push(TlibSection {
                name,
                kind,
                memory_size,
                data,
            });
        }

        let mut exports = Vec::with_capacity(exp_count);
        for _ in 0..exp_count {
            let name = r.read_string()?;
            let sec = u32::try_from(r.read_int::<12>()?)
                .map_err(|_| TlibError::InvalidFormat("negative export section index".into()))?;
            let offset = r.read_int::<27>()?;
            if sec as usize >= sections.len()
                || offset < 0
                || offset > sections[sec as usize].memory_size
            {
                return Err(TlibError::InvalidFormat(format!(
                    "export '{name}' out of section bounds"
                )));
            }
            let abi_fingerprint = r.read_int::<27>()?;
            let metadata = r.read_bytes()?;
            exports.push(TlibExport {
                name,
                section: sec,
                offset,
                abi_fingerprint,
                metadata,
            });
        }

        let mut imports = Vec::with_capacity(imp_count);
        for _ in 0..imp_count {
            let name = r.read_string()?;
            let abi_fingerprint = r.read_int::<27>()?;
            imports.push(TlibImport {
                name,
                abi_fingerprint,
            });
        }

        let mut relocs = Vec::with_capacity(rel_count);
        for _ in 0..rel_count {
            let sec = u32::try_from(r.read_int::<12>()?)
                .map_err(|_| TlibError::InvalidFormat("negative reloc section index".into()))?;
            if sec as usize >= sections.len() || sections[sec as usize].kind == SectionKind::Bss {
                return Err(TlibError::InvalidFormat("invalid reloc section".into()));
            }
            let offset = r.read_int::<27>()?;
            let tk = r.read_int::<2>()?;
            let ti = u32::try_from(r.read_int::<15>()?)
                .map_err(|_| TlibError::InvalidFormat("negative reloc target index".into()))?;
            let target = match tk {
                0 => {
                    if ti as usize >= sections.len() {
                        return Err(TlibError::InvalidFormat(
                            "reloc section out of range".into(),
                        ));
                    }
                    RelocTarget::Section(ti)
                }
                1 => {
                    if ti as usize >= exports.len() {
                        return Err(TlibError::InvalidFormat("reloc export out of range".into()));
                    }
                    RelocTarget::Export(ti)
                }
                2 => {
                    if ti as usize >= imports.len() {
                        return Err(TlibError::InvalidFormat("reloc import out of range".into()));
                    }
                    RelocTarget::Import(ti)
                }
                other => {
                    return Err(TlibError::InvalidFormat(format!(
                        "unknown reloc target kind {other}"
                    )));
                }
            };
            let kind = match r.read_int::<3>()? {
                0 => RelocKind::Abs27,
                1 => RelocKind::Abs9,
                2 => RelocKind::Rel27,
                3 => RelocKind::Rel9,
                other => {
                    return Err(TlibError::InvalidFormat(format!(
                        "unknown reloc kind {other}"
                    )));
                }
            };
            let width = match kind {
                RelocKind::Abs27 | RelocKind::Rel27 => 27i64,
                RelocKind::Abs9 | RelocKind::Rel9 => 9i64,
            };
            if offset < 0 || offset + width > sections[sec as usize].data.len() as i64 {
                return Err(TlibError::InvalidFormat(format!(
                    "reloc offset {offset} out of initialized data bounds"
                )));
            }
            let addend = r.read_int::<27>()?;
            relocs.push(TlibReloc {
                section: sec,
                offset,
                target,
                kind,
                addend,
            });
        }

        let mut stubs = Vec::with_capacity(stub_count);
        for _ in 0..stub_count {
            let path_len = r.read_count::<9>(27)?;
            let mut module_path = Vec::with_capacity(path_len);
            for _ in 0..path_len {
                module_path.push(r.read_string()?);
            }
            let kind = match r.read_int::<2>()? {
                0 => StubKind::InterfaceHeader,
                1 => StubKind::GenericTemplate,
                other => {
                    return Err(TlibError::InvalidFormat(format!(
                        "unknown stub kind {other}"
                    )));
                }
            };
            let content = r.read_string()?;
            stubs.push(TlibStub {
                module_path,
                kind,
                content,
            });
        }

        r.finish()?;
        let archive = Self {
            meta,
            sections,
            exports,
            imports,
            relocs,
            stubs,
            dyna_needs,
            dyna_imports,
        };
        archive.validate_dyna_tables()?;
        Ok(archive)
    }
}
