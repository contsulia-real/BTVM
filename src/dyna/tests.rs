use super::*;
use crate::memory::Permissions;
use crate::pkg_meta::{ContentHash, DynaImport, DynaNeed, PackageMeta, SemVer};

#[test]
fn dyna_codec_roundtrip_and_wx_corruption_checks() {
    let mut img = DynaImage {
        meta: PackageMeta::new("sample", SemVer::new(1, 2, 3), ContentHash::ZERO),
        segments: vec![
            DynaSegment {
                rel_addr: 0,
                memory_size: 40,
                perms: Permissions {
                    read: true,
                    write: false,
                    exec: true,
                },
                data: vec![0; 27],
            },
            DynaSegment {
                rel_addr: 4096,
                memory_size: 4096,
                perms: Permissions {
                    read: true,
                    write: true,
                    exec: false,
                },
                data: vec![1; 27],
            },
        ],
        exports: vec![DynaExport {
            name: "hello".into(),
            seg_idx: 0,
            offset: 0,
            abi_fingerprint: 12345,
        }],
        relocs: vec![DynaReloc {
            seg_idx: 0,
            offset: 0,
            kind: DynaRelocKind::Abs27,
            target_rel_addr: 4096,
        }],
        stubs: vec![DynaStub {
            module_path: vec!["lib".into()],
            kind: DynaStubKind::InterfaceHeader,
            content: "pub func hello() -> i27 extern dyna \"hello\" 12345\n".into(),
        }],
        dyna_needs: vec![DynaNeed {
            name: "dep".into(),
            version_req: "^0.1.0".into(),
            preferred_hash: ContentHash::ZERO,
        }],
        dyna_imports: vec![DynaImport {
            need_idx: 0,
            symbol: "foo".into(),
            abi_fingerprint: 99,
            slot_seg_idx: 1,
            slot_offset: 27,
        }],
        init: Some(DynaHook {
            seg_idx: 0,
            offset: 0,
        }),
        fini: None,
    };
    let hash = img.finalize_hash().unwrap();
    assert!(!hash.is_zero());
    assert_eq!(img.compute_content_hash().unwrap(), hash);

    let bytes = img.to_bytes().unwrap();
    assert!(DynaImage::is_dyna_bytes(&bytes));
    let decoded = DynaImage::from_bytes(&bytes).unwrap();
    assert_eq!(decoded, img);

    let mut bad_wx = img.clone();
    bad_wx.segments[0].perms.write = true;
    assert_eq!(
        bad_wx.validate(),
        Err(DynaError::WritableExecutableSegment(0))
    );

    let mut corrupted = bytes.clone();
    corrupted[0] = 250;
    assert!(matches!(
        DynaImage::from_bytes(&corrupted),
        Err(DynaError::InvalidPackedByte {
            offset: 0,
            byte: 250
        })
    ));

    let mut trailing = bytes;
    trailing.push(121);
    assert_eq!(
        DynaImage::from_bytes(&trailing),
        Err(DynaError::TrailingBytes { count: 1 })
    );
}
