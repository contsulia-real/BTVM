use crate::core::{Trit, decode_balanced_i64, encode_balanced_i64, pack_5trits, unpack_5trits};
use crate::memory::Permissions;
use crate::pkg_meta::{ContentHash, DynaImport, DynaNeed, PackageMeta, SemVer};

use super::{
    DYNA_MAGIC, DYNA_VERSION, DynaError, DynaExport, DynaHook, DynaImage, DynaReloc, DynaRelocKind,
    DynaSegment, DynaStub, DynaStubKind,
};

struct PackedReader<'a> {
    bytes: &'a [u8],
    pos: u128,
    block: [Trit; 5],
}

impl<'a> PackedReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            block: [0; 5],
        }
    }

    fn remaining(&self) -> u128 {
        self.bytes.len() as u128 * 5 - self.pos
    }

    fn require(&self, need: u128) -> Result<(), DynaError> {
        let rem = self.remaining();
        if rem < need {
            return Err(DynaError::UnexpectedEof {
                required_trits: need,
                remaining_trits: rem,
            });
        }
        Ok(())
    }

    fn read_trit(&mut self) -> Result<Trit, DynaError> {
        let slot = (self.pos % 5) as usize;
        if slot == 0 {
            self.require(1)?;
            let offset = (self.pos / 5) as usize;
            let byte = self.bytes[offset];
            self.block =
                unpack_5trits(byte).map_err(|_| DynaError::InvalidPackedByte { offset, byte })?;
        }
        self.pos += 1;
        Ok(self.block[slot])
    }

    fn read_fixed<const W: usize>(&mut self) -> Result<[Trit; W], DynaError> {
        let mut out = [0; W];
        for t in &mut out {
            *t = self.read_trit()?;
        }
        Ok(out)
    }

    fn read_int<const W: usize>(&mut self) -> Result<i64, DynaError> {
        Ok(decode_balanced_i64(&self.read_fixed::<W>()?).expect("valid integer width <= 27"))
    }

    fn read_trits_vec(&mut self, len: usize) -> Result<Vec<Trit>, DynaError> {
        self.require(len as u128)?;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.read_trit()?);
        }
        Ok(out)
    }

    fn read_string(&mut self, ctx: &str) -> Result<String, DynaError> {
        let raw_len = self.read_int::<27>()?;
        if raw_len < 0 {
            return Err(DynaError::InvalidCount(format!(
                "negative {ctx} length {raw_len}"
            )));
        }
        let need_trits = (raw_len as u128).saturating_mul(9);
        self.require(need_trits)?;
        let byte_len = raw_len as usize;
        let mut bytes = Vec::with_capacity(byte_len);
        for _ in 0..byte_len {
            let v = self.read_int::<9>()?;
            if !(0..=255).contains(&v) {
                return Err(DynaError::InvalidFormat(format!(
                    "non-byte value {v} in {ctx}"
                )));
            }
            bytes.push(v as u8);
        }
        String::from_utf8(bytes)
            .map_err(|_| DynaError::InvalidFormat(format!("invalid UTF-8 in {ctx}")))
    }

    fn read_hash(&mut self, ctx: &str) -> Result<ContentHash, DynaError> {
        self.require(32 * 9)?;
        let mut out = [0u8; 32];
        for b in &mut out {
            let v = self.read_int::<9>()?;
            if !(0..=255).contains(&v) {
                return Err(DynaError::InvalidFormat(format!(
                    "non-byte value {v} in {ctx}"
                )));
            }
            *b = v as u8;
        }
        Ok(ContentHash(out))
    }

    fn read_semver(&mut self, ctx: &str) -> Result<SemVer, DynaError> {
        let major = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| DynaError::InvalidFormat(format!("invalid SemVer major in {ctx}")))?;
        let minor = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| DynaError::InvalidFormat(format!("invalid SemVer minor in {ctx}")))?;
        let patch = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| DynaError::InvalidFormat(format!("invalid SemVer patch in {ctx}")))?;
        Ok(SemVer::new(major, minor, patch))
    }

    fn finish(self) -> Result<(), DynaError> {
        let used = self.pos.div_ceil(5) as usize;
        if self.bytes.len() != used {
            return Err(DynaError::TrailingBytes {
                count: self.bytes.len() - used,
            });
        }
        let start = (self.pos % 5) as usize;
        if start != 0
            && let Some(off) = self.block[start..].iter().position(|&t| t != 0)
        {
            return Err(DynaError::NonzeroPadding {
                trit_offset: self.pos + off as u128,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct PackedWriter {
    bytes: Vec<u8>,
    block: [Trit; 5],
    used: usize,
}

impl PackedWriter {
    fn write_trits(&mut self, trits: &[Trit]) {
        for &t in trits {
            self.block[self.used] = t;
            self.used += 1;
            if self.used == 5 {
                self.bytes.push(pack_5trits(self.block));
                self.block = [0; 5];
                self.used = 0;
            }
        }
    }

    fn write_int(&mut self, value: i64, width: usize) {
        self.write_trits(&encode_balanced_i64(value, width).expect("validated .dyna field"));
    }

    fn write_string(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.write_int(bytes.len() as i64, 27);
        for &b in bytes {
            self.write_int(i64::from(b), 9);
        }
    }

    fn write_hash(&mut self, hash: &ContentHash) {
        for &b in &hash.0 {
            self.write_int(i64::from(b), 9);
        }
    }

    fn write_semver(&mut self, ver: SemVer) {
        self.write_int(i64::from(ver.major), 27);
        self.write_int(i64::from(ver.minor), 27);
        self.write_int(i64::from(ver.patch), 27);
    }

    fn write_perms(&mut self, perms: Permissions) {
        self.write_trits(&[
            Trit::from(perms.read),
            Trit::from(perms.write),
            Trit::from(perms.exec),
        ]);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 {
            self.bytes.push(pack_5trits(self.block));
        }
        self.bytes
    }
}

fn decode_perms(trits: [Trit; 3]) -> Result<Permissions, DynaError> {
    for t in trits {
        if !matches!(t, 0 | 1) {
            return Err(DynaError::InvalidPermissionTrit(t));
        }
    }
    Ok(Permissions {
        read: trits[0] == 1,
        write: trits[1] == 1,
        exec: trits[2] == 1,
    })
}

fn read_hook(reader: &mut PackedReader<'_>, label: &str) -> Result<Option<DynaHook>, DynaError> {
    let present = reader.read_int::<1>()?;
    let seg_raw = reader.read_int::<27>()?;
    let off = reader.read_int::<27>()?;
    match present {
        0 => Ok(None),
        1 => {
            let seg_idx = u32::try_from(seg_raw).map_err(|_| {
                DynaError::InvalidFormat(format!("invalid {label} hook segment index {seg_raw}"))
            })?;
            Ok(Some(DynaHook {
                seg_idx,
                offset: off,
            }))
        }
        other => Err(DynaError::InvalidFormat(format!(
            "invalid {label} hook flag {other}"
        ))),
    }
}

fn write_hook(writer: &mut PackedWriter, hook: Option<DynaHook>) {
    match hook {
        None => {
            writer.write_int(0, 1);
            writer.write_int(0, 27);
            writer.write_int(0, 27);
        }
        Some(h) => {
            writer.write_int(1, 1);
            writer.write_int(i64::from(h.seg_idx), 27);
            writer.write_int(h.offset, 27);
        }
    }
}

impl DynaImage {
    pub fn is_dyna_bytes(bytes: &[u8]) -> bool {
        let mut r = PackedReader::new(bytes);
        r.require(12).is_ok()
            && r.read_fixed::<9>().is_ok_and(|m| m == DYNA_MAGIC)
            && r.read_int::<3>().is_ok_and(|v| v == DYNA_VERSION)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DynaError> {
        self.validate()?;
        let mut w = PackedWriter::default();
        w.write_trits(&DYNA_MAGIC);
        w.write_int(DYNA_VERSION, 3);
        w.write_int(self.segments.len() as i64, 27);
        w.write_int(self.exports.len() as i64, 27);
        w.write_int(self.relocs.len() as i64, 27);
        w.write_int(self.stubs.len() as i64, 27);
        w.write_int(self.dyna_needs.len() as i64, 27);
        w.write_int(self.dyna_imports.len() as i64, 27);
        w.write_string(&self.meta.name);
        w.write_semver(self.meta.version);
        w.write_hash(&self.meta.content_hash);
        write_hook(&mut w, self.init);
        write_hook(&mut w, self.fini);

        for seg in &self.segments {
            w.write_int(seg.rel_addr, 27);
            w.write_int(seg.memory_size, 27);
            w.write_perms(seg.perms);
            w.write_int(seg.data.len() as i64, 27);
            w.write_trits(&seg.data);
        }
        for exp in &self.exports {
            w.write_string(&exp.name);
            w.write_int(i64::from(exp.seg_idx), 27);
            w.write_int(exp.offset, 27);
            w.write_int(exp.abi_fingerprint, 27);
        }
        for rel in &self.relocs {
            w.write_int(i64::from(rel.seg_idx), 27);
            w.write_int(rel.offset, 27);
            w.write_int(
                match rel.kind {
                    DynaRelocKind::Abs27 => 0,
                    DynaRelocKind::Abs9 => 1,
                },
                3,
            );
            w.write_int(rel.target_rel_addr, 27);
        }
        for stub in &self.stubs {
            w.write_int(
                match stub.kind {
                    DynaStubKind::InterfaceHeader => 0,
                    DynaStubKind::GenericTemplate => 1,
                },
                3,
            );
            w.write_int(stub.module_path.len() as i64, 27);
            for seg in &stub.module_path {
                w.write_string(seg);
            }
            w.write_string(&stub.content);
        }
        for need in &self.dyna_needs {
            w.write_string(&need.name);
            w.write_string(&need.version_req);
            w.write_hash(&need.preferred_hash);
        }
        for imp in &self.dyna_imports {
            w.write_int(i64::from(imp.need_idx), 27);
            w.write_string(&imp.symbol);
            w.write_int(imp.abi_fingerprint, 27);
            w.write_int(i64::from(imp.slot_seg_idx), 27);
            w.write_int(imp.slot_offset, 27);
        }
        Ok(w.finish())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DynaError> {
        let mut r = PackedReader::new(bytes);
        r.require(284)?;
        if r.read_fixed::<9>()? != DYNA_MAGIC {
            return Err(DynaError::InvalidMagic);
        }
        let ver = r.read_int::<3>()?;
        if ver != DYNA_VERSION {
            return Err(DynaError::UnsupportedVersion(ver));
        }
        let seg_count = r.read_int::<27>()?;
        let exp_count = r.read_int::<27>()?;
        let rel_count = r.read_int::<27>()?;
        let stub_count = r.read_int::<27>()?;
        let need_count = r.read_int::<27>()?;
        let imp_count = r.read_int::<27>()?;
        if seg_count < 1
            || exp_count < 0
            || rel_count < 0
            || stub_count < 0
            || need_count < 0
            || imp_count < 0
        {
            return Err(DynaError::InvalidCount(
                "negative or empty .dyna table count".into(),
            ));
        }
        let meta = PackageMeta {
            name: r.read_string("package meta name")?,
            version: r.read_semver("package meta version")?,
            content_hash: r.read_hash("package meta hash")?,
        };
        let init = read_hook(&mut r, "init")?;
        let fini = read_hook(&mut r, "fini")?;

        r.require((seg_count as u128).saturating_mul(84))?;
        let mut segments = Vec::with_capacity(seg_count as usize);
        for _ in 0..seg_count {
            let rel_addr = r.read_int::<27>()?;
            let memory_size = r.read_int::<27>()?;
            let perms = decode_perms(r.read_fixed::<3>()?)?;
            let data_len = r.read_int::<27>()?;
            if data_len < 0 {
                return Err(DynaError::InvalidCount(format!(
                    "negative segment data_len {data_len}"
                )));
            }
            let data = r.read_trits_vec(data_len as usize)?;
            segments.push(DynaSegment {
                rel_addr,
                memory_size,
                perms,
                data,
            });
        }

        r.require((exp_count as u128).saturating_mul(108))?;
        let mut exports = Vec::with_capacity(exp_count as usize);
        for _ in 0..exp_count {
            let name = r.read_string("export name")?;
            let seg_raw = r.read_int::<27>()?;
            let seg_idx = u32::try_from(seg_raw).map_err(|_| {
                DynaError::InvalidFormat(format!("invalid export segment index {seg_raw}"))
            })?;
            let offset = r.read_int::<27>()?;
            let abi_fingerprint = r.read_int::<27>()?;
            exports.push(DynaExport {
                name,
                seg_idx,
                offset,
                abi_fingerprint,
            });
        }

        r.require((rel_count as u128).saturating_mul(84))?;
        let mut relocs = Vec::with_capacity(rel_count as usize);
        for _ in 0..rel_count {
            let seg_raw = r.read_int::<27>()?;
            let seg_idx = u32::try_from(seg_raw).map_err(|_| {
                DynaError::InvalidFormat(format!("invalid reloc segment index {seg_raw}"))
            })?;
            let offset = r.read_int::<27>()?;
            let kind = match r.read_int::<3>()? {
                0 => DynaRelocKind::Abs27,
                1 => DynaRelocKind::Abs9,
                other => {
                    return Err(DynaError::InvalidFormat(format!(
                        "unknown .dyna reloc kind {other}"
                    )));
                }
            };
            let target_rel_addr = r.read_int::<27>()?;
            relocs.push(DynaReloc {
                seg_idx,
                offset,
                kind,
                target_rel_addr,
            });
        }

        r.require((stub_count as u128).saturating_mul(57))?;
        let mut stubs = Vec::with_capacity(stub_count as usize);
        for _ in 0..stub_count {
            let kind = match r.read_int::<3>()? {
                0 => DynaStubKind::InterfaceHeader,
                1 => DynaStubKind::GenericTemplate,
                other => {
                    return Err(DynaError::InvalidFormat(format!(
                        "unknown .dyna stub kind {other}"
                    )));
                }
            };
            let path_len = r.read_int::<27>()?;
            if path_len < 1 {
                return Err(DynaError::InvalidCount(
                    "invalid .dyna stub module_path length".into(),
                ));
            }
            r.require((path_len as u128).saturating_mul(27))?;
            let mut module_path = Vec::with_capacity(path_len as usize);
            for _ in 0..path_len {
                module_path.push(r.read_string("stub module path")?);
            }
            let content = r.read_string("stub content")?;
            stubs.push(DynaStub {
                module_path,
                kind,
                content,
            });
        }

        r.require((need_count as u128).saturating_mul(342))?;
        let mut dyna_needs = Vec::with_capacity(need_count as usize);
        for _ in 0..need_count {
            let name = r.read_string("dyna need name")?;
            let version_req = r.read_string("dyna need version_req")?;
            let preferred_hash = r.read_hash("dyna need hash")?;
            dyna_needs.push(DynaNeed {
                name,
                version_req,
                preferred_hash,
            });
        }

        r.require((imp_count as u128).saturating_mul(135))?;
        let mut dyna_imports = Vec::with_capacity(imp_count as usize);
        for _ in 0..imp_count {
            let need_raw = r.read_int::<27>()?;
            let need_idx = u32::try_from(need_raw).map_err(|_| {
                DynaError::InvalidFormat(format!("invalid dyna import need_idx {need_raw}"))
            })?;
            let symbol = r.read_string("dyna import symbol")?;
            let abi_fingerprint = r.read_int::<27>()?;
            let seg_raw = r.read_int::<27>()?;
            let slot_seg_idx = u32::try_from(seg_raw).map_err(|_| {
                DynaError::InvalidFormat(format!("invalid dyna import seg_idx {seg_raw}"))
            })?;
            let slot_offset = r.read_int::<27>()?;
            dyna_imports.push(DynaImport {
                need_idx,
                symbol,
                abi_fingerprint,
                slot_seg_idx,
                slot_offset,
            });
        }

        r.finish()?;
        let image = Self {
            meta,
            segments,
            exports,
            relocs,
            stubs,
            dyna_needs,
            dyna_imports,
            init,
            fini,
        };
        image.validate()?;
        Ok(image)
    }
}
