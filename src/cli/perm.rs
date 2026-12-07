use std::error::Error;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use crate::perm::PermissionStore;
use crate::perm::store::FilePermissionStore;

pub(super) enum PermAction {
    List,
    Revoke {
        target: String,
        perm: Option<String>,
    },
    Clear,
}

pub(super) fn parse_perm_args(args: Vec<OsString>) -> Result<PermAction, String> {
    let mut iter = args.into_iter();
    let Some(sub) = iter.next() else {
        return Err("`btvm perm` requires a subcommand (`list`, `revoke`, or `clear`)".into());
    };
    let sub_str = sub
        .to_str()
        .ok_or_else(|| format!("unknown `perm` subcommand '{}'", sub.to_string_lossy()))?;
    match sub_str {
        "list" => {
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument '{}' for `btvm perm list`",
                    extra.to_string_lossy()
                ));
            }
            Ok(PermAction::List)
        }
        "clear" => {
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument '{}' for `btvm perm clear`",
                    extra.to_string_lossy()
                ));
            }
            Ok(PermAction::Clear)
        }
        "revoke" => {
            let target = iter
                .next()
                .ok_or("`btvm perm revoke` requires <pkg_or_hash>")?
                .into_string()
                .map_err(|_| "<pkg_or_hash> must be valid UTF-8".to_string())?;
            let perm = match iter.next() {
                Some(p) => Some(
                    p.into_string()
                        .map_err(|_| "<perm> must be valid UTF-8".to_string())?,
                ),
                None => None,
            };
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument '{}' for `btvm perm revoke`",
                    extra.to_string_lossy()
                ));
            }
            Ok(PermAction::Revoke { target, perm })
        }
        other => Err(format!("unknown `perm` subcommand '{other}'")),
    }
}

pub(super) fn run_perm_command(
    action: PermAction,
    out: &mut dyn Write,
) -> Result<i32, Box<dyn Error>> {
    run_perm_command_with_store(action, None, out)
}

pub(super) fn run_perm_command_with_store(
    action: PermAction,
    store_path: Option<PathBuf>,
    out: &mut dyn Write,
) -> Result<i32, Box<dyn Error>> {
    let mut store = match store_path {
        Some(path) => FilePermissionStore::new(path),
        None => FilePermissionStore::open_default()?,
    };
    match action {
        PermAction::List => {
            let entries = store.list()?;
            if entries.is_empty() {
                writeln!(out, "(no persisted permissions)")?;
            } else {
                for e in entries {
                    let short = &e.content_hash_hex[..e.content_hash_hex.len().min(16)];
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}\t{}",
                        e.pkg_name, e.pkg_version, short, e.permission, e.grant
                    )?;
                }
            }
            Ok(0)
        }
        PermAction::Revoke { target, perm } => {
            let removed = store.revoke(&target, perm.as_deref())?;
            writeln!(out, "revoked {removed} entry(s)")?;
            Ok(0)
        }
        PermAction::Clear => {
            let cleared = store.clear()?;
            writeln!(out, "cleared {cleared} entry(s)")?;
            Ok(0)
        }
    }
}
