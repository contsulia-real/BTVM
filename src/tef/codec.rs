use crate::core::{Trit, decode_balanced_i64, encode_balanced_i64, pack_5trits, unpack_5trits};
use crate::memory::{MemoryError, Permissions};
use crate::perm::PermissionManifest;
use crate::pkg_meta::{ContentHash, DynaImport, DynaNeed, PackageMeta, SemVer};

use super::{
    SegmentIndex, TEF_HEADER_TRITS, TEF_MAGIC, TEF_SEGMENT_HEADER_TRITS, TEF_VERSION,
    TEF_VERSION_V2, TefError, TefProgram, TefSegment, segment_end, validate_segment_count,
    validate_segment_sizes,
};

struct PackedReader<'a> {
    bytes: &'a [u8],
    position: u128,
    block: [Trit; 5],
}

impl PackedReader<'_> {
    fn remaining(&self) -> u128 {
        self.bytes.len() as u128 * 5 - self.position
    }

    fn require(&self, required_trits: u128) -> Result<(), TefError> {
        let remaining_trits = self.remaining();
        if remaining_trits < required_trits {
            return Err(TefError::UnexpectedEof {
                required_trits,
                remaining_trits,
            });
        }
        Ok(())
    }

    fn read_trit(&mut self) -> Result<Trit, TefError> {
        let slot = (self.position % 5) as usize;
        if slot == 0 {
            self.require(1)?;
            let offset = (self.position / 5) as usize;
            let byte = self.bytes[offset];
            self.block =
                unpack_5trits(byte).map_err(|_| TefError::InvalidPackedByte { offset, byte })?;
        }
        self.position += 1;
        Ok(self.block[slot])
    }

    fn read<const WIDTH: usize>(&mut self) -> Result<[Trit; WIDTH], TefError> {
        let mut trits = [0; WIDTH];
        for trit in &mut trits {
            *trit = self.read_trit()?;
        }
        Ok(trits)
    }

    fn read_int<const WIDTH: usize>(&mut self) -> Result<i64, TefError> {
        Ok(decode_balanced_i64(&self.read::<WIDTH>()?)
            .expect("valid packed integer field up to 30T"))
    }

    fn read_string(&mut self, ctx: &str) -> Result<String, TefError> {
        let raw_len = self.read_int::<27>()?;
        if raw_len < 0 {
            return Err(TefError::InvalidFormat(format!(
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
                return Err(TefError::InvalidFormat(format!(
                    "non-byte value {v} in {ctx}"
                )));
            }
            bytes.push(v as u8);
        }
        String::from_utf8(bytes)
            .map_err(|_| TefError::InvalidFormat(format!("invalid UTF-8 in {ctx}")))
    }

    fn read_hash(&mut self, ctx: &str) -> Result<ContentHash, TefError> {
        self.require(32 * 9)?;
        let mut out = [0u8; 32];
        for b in &mut out {
            let v = self.read_int::<9>()?;
            if !(0..=255).contains(&v) {
                return Err(TefError::InvalidFormat(format!(
                    "non-byte hash value {v} in {ctx}"
                )));
            }
            *b = v as u8;
        }
        Ok(ContentHash(out))
    }

    fn read_semver(&mut self, ctx: &str) -> Result<SemVer, TefError> {
        let major = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| TefError::InvalidFormat(format!("invalid SemVer major in {ctx}")))?;
        let minor = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| TefError::InvalidFormat(format!("invalid SemVer minor in {ctx}")))?;
        let patch = u32::try_from(self.read_int::<27>()?)
            .map_err(|_| TefError::InvalidFormat(format!("invalid SemVer patch in {ctx}")))?;
        Ok(SemVer::new(major, minor, patch))
    }

    fn finish(self) -> Result<(), TefError> {
        let used_bytes = self.position.div_ceil(5) as usize;
        if self.bytes.len() != used_bytes {
            return Err(TefError::TrailingBytes {
                count: self.bytes.len() - used_bytes,
            });
        }
        let start = (self.position % 5) as usize;
        if start != 0
            && let Some(offset) = self.block[start..].iter().position(|&trit| trit != 0)
        {
            return Err(TefError::NonzeroPadding {
                trit_offset: self.position + offset as u128,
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
    fn write(&mut self, trits: &[Trit]) {
        for &trit in trits {
            self.block[self.used] = trit;
            self.used += 1;
            if self.used == 5 {
                self.bytes.push(pack_5trits(self.block));
                self.block = [0; 5];
                self.used = 0;
            }
        }
    }

    fn write_int(&mut self, value: i64, width: usize) {
        self.write(&encode_balanced_i64(value, width).expect("validated TEF integer field"));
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

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 {
            self.bytes.push(pack_5trits(self.block));
        }
        self.bytes
    }
}

pub(super) fn decode_tef(bytes: &[u8]) -> Result<TefProgram, TefError> {
    let mut reader = PackedReader {
        bytes,
        position: 0,
        block: [0; 5],
    };
    reader.require(TEF_HEADER_TRITS as u128)?;
    if reader.read::<9>()? != TEF_MAGIC {
        return Err(TefError::InvalidMagic);
    }
    let version = reader.read_int::<3>()?;
    if version != TEF_VERSION && version != TEF_VERSION_V2 {
        return Err(TefError::UnsupportedVersion(version));
    }
    let entry = reader.read_int::<27>()?;
    let count = reader.read_int::<30>()?;
    validate_segment_count(count.into())?;

    let remaining_trits = reader.remaining();
    if remaining_trits < count as u128 * TEF_SEGMENT_HEADER_TRITS as u128 {
        return Err(TefError::InsufficientSegmentHeaders {
            count,
            remaining_trits,
        });
    }

    let mut segments = Vec::new();
    let mut index = SegmentIndex::new();
    for remaining_segments in (0..count).rev() {
        let segment = segments.len();
        let address = reader.read_int::<27>()?;
        let memory_size = reader.read_int::<30>()?;
        let data_size = reader.read_int::<30>()?;
        validate_segment_sizes(segment, memory_size, data_size.into())?;
        let perms = Permissions::try_from(reader.read::<3>()?).map_err(|err| match err {
            MemoryError::InvalidPermissionTrit(trit) => {
                TefError::InvalidPermissionTrit { segment, trit }
            }
            _ => unreachable!("permission conversion returned {err}"),
        })?;
        reader.require(
            data_size as u128 + remaining_segments as u128 * TEF_SEGMENT_HEADER_TRITS as u128,
        )?;

        let len = usize::try_from(data_size).map_err(|_| TefError::AllocationFailed)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(|_| TefError::AllocationFailed)?;
        for _ in 0..len {
            data.push(reader.read_trit()?);
        }
        let end = segment_end(segment, address, memory_size)?;
        super::index_segment(&mut index, segment, address, end)?;
        segments
            .try_reserve(1)
            .map_err(|_| TefError::AllocationFailed)?;
        segments.push(TefSegment {
            address,
            memory_size,
            perms,
            data,
        });
    }

    let (meta, permissions, dyna_needs, dyna_imports) = if version == TEF_VERSION_V2 {
        let has_meta = reader.read_int::<1>()?;
        let (meta, permissions) = match has_meta {
            0 => (None, PermissionManifest::default()),
            1 => {
                let name = reader.read_string("package meta name")?;
                let version = reader.read_semver("package meta version")?;
                let content_hash = reader.read_hash("package meta hash")?;
                (
                    Some(PackageMeta {
                        name,
                        version,
                        content_hash,
                    }),
                    PermissionManifest::default(),
                )
            }
            -1 => {
                let name = reader.read_string("package meta name")?;
                let version = reader.read_semver("package meta version")?;
                let content_hash = reader.read_hash("package meta hash")?;
                let perm_count = reader.read_int::<27>()?;
                if perm_count < 0 {
                    return Err(TefError::InvalidFormat(format!(
                        "negative TEF permissions count {perm_count}"
                    )));
                }
                reader.require((perm_count as u128).saturating_mul(27))?;
                let mut rules = Vec::with_capacity(perm_count as usize);
                for _ in 0..perm_count {
                    rules.push(reader.read_string("permission rule")?);
                }
                let perms = PermissionManifest::new(rules).map_err(TefError::InvalidFormat)?;
                (
                    Some(PackageMeta {
                        name,
                        version,
                        content_hash,
                    }),
                    perms,
                )
            }
            other => {
                return Err(TefError::InvalidFormat(format!(
                    "invalid TEF package meta flag {other}"
                )));
            }
        };
        let need_count = reader.read_int::<27>()?;
        if need_count < 0 {
            return Err(TefError::InvalidFormat(format!(
                "negative TEF dyna_needs count {need_count}"
            )));
        }
        reader.require((need_count as u128).saturating_mul(342))?;
        let mut dyna_needs = Vec::with_capacity(need_count as usize);
        for _ in 0..need_count {
            let name = reader.read_string("dyna need name")?;
            let version_req = reader.read_string("dyna need version_req")?;
            let preferred_hash = reader.read_hash("dyna need hash")?;
            dyna_needs.push(DynaNeed {
                name,
                version_req,
                preferred_hash,
            });
        }
        let imp_count = reader.read_int::<27>()?;
        if imp_count < 0 {
            return Err(TefError::InvalidFormat(format!(
                "negative TEF dyna_imports count {imp_count}"
            )));
        }
        reader.require((imp_count as u128).saturating_mul(135))?;
        let mut dyna_imports = Vec::with_capacity(imp_count as usize);
        for _ in 0..imp_count {
            let need_raw = reader.read_int::<27>()?;
            let need_idx = u32::try_from(need_raw).map_err(|_| {
                TefError::InvalidFormat(format!("invalid dyna import need_idx {need_raw}"))
            })?;
            let symbol = reader.read_string("dyna import symbol")?;
            let abi_fingerprint = reader.read_int::<27>()?;
            let seg_raw = reader.read_int::<27>()?;
            let slot_seg_idx = u32::try_from(seg_raw).map_err(|_| {
                TefError::InvalidFormat(format!("invalid dyna import seg_idx {seg_raw}"))
            })?;
            let slot_offset = reader.read_int::<27>()?;
            dyna_imports.push(DynaImport {
                need_idx,
                symbol,
                abi_fingerprint,
                slot_seg_idx,
                slot_offset,
            });
        }
        (meta, permissions, dyna_needs, dyna_imports)
    } else {
        (None, PermissionManifest::default(), Vec::new(), Vec::new())
    };

    reader.finish()?;
    let program = TefProgram {
        entry,
        segments,
        meta,
        permissions,
        dyna_needs,
        dyna_imports,
    };
    program.validate()?;
    Ok(program)
}

pub(super) fn encode_tef(program: &TefProgram) -> Result<Vec<u8>, TefError> {
    program.validate()?;
    let logical_trits = program
        .segments
        .iter()
        .fold(TEF_HEADER_TRITS as u128, |total, segment| {
            total + TEF_SEGMENT_HEADER_TRITS as u128 + segment.data.len() as u128
        });
    let len = usize::try_from(logical_trits.div_ceil(5)).map_err(|_| TefError::AllocationFailed)?;
    let mut writer = PackedWriter::default();
    writer
        .bytes
        .try_reserve_exact(len)
        .map_err(|_| TefError::AllocationFailed)?;

    let version = program.format_version();
    writer.write(&TEF_MAGIC);
    writer.write_int(version, 3);
    writer.write_int(program.entry, 27);
    writer.write_int(program.segments.len() as i64, 30);
    for segment in &program.segments {
        writer.write_int(segment.address, 27);
        writer.write_int(segment.memory_size, 30);
        writer.write_int(segment.data.len() as i64, 30);
        writer.write(&[
            Trit::from(segment.perms.read),
            Trit::from(segment.perms.write),
            Trit::from(segment.perms.exec),
        ]);
        writer.write(&segment.data);
    }

    if version == TEF_VERSION_V2 {
        if !program.permissions.is_empty() {
            let meta = program.meta.as_ref().ok_or_else(|| {
                TefError::InvalidFormat("TEF with permissions requires PackageMeta".into())
            })?;
            writer.write_int(-1, 1);
            writer.write_string(&meta.name);
            writer.write_semver(meta.version);
            writer.write_hash(&meta.content_hash);
            let rules = program.permissions.rules();
            writer.write_int(rules.len() as i64, 27);
            for rule in rules {
                writer.write_string(rule);
            }
        } else {
            match &program.meta {
                None => writer.write_int(0, 1),
                Some(meta) => {
                    writer.write_int(1, 1);
                    writer.write_string(&meta.name);
                    writer.write_semver(meta.version);
                    writer.write_hash(&meta.content_hash);
                }
            }
        }
        writer.write_int(program.dyna_needs.len() as i64, 27);
        for need in &program.dyna_needs {
            writer.write_string(&need.name);
            writer.write_string(&need.version_req);
            writer.write_hash(&need.preferred_hash);
        }
        writer.write_int(program.dyna_imports.len() as i64, 27);
        for imp in &program.dyna_imports {
            writer.write_int(i64::from(imp.need_idx), 27);
            writer.write_string(&imp.symbol);
            writer.write_int(imp.abi_fingerprint, 27);
            writer.write_int(i64::from(imp.slot_seg_idx), 27);
            writer.write_int(imp.slot_offset, 27);
        }
    }

    Ok(writer.finish())
}
