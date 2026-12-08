//! Release gate for the shipped `Pico.exe`.
//!
//! Checks the PE image for the properties a release must have:
//!
//! * no `RT_MANIFEST` resource (an embedded manifest is what breaks
//!   side-by-side activation; icons are inert data and are allowed);
//! * with `--expect-icon`, both `RT_ICON` and `RT_GROUP_ICON` present;
//! * a static CRT: no `vcruntime`, `msvcp` or `api-ms-win-crt` imports;
//! * the `WINDOWS_GUI` subsystem.
//!
//! Usage: `cargo run --no-default-features --example pe_gate -- [--manifest-only] [--expect-icon] <exe>`
//!
//! Exit code 0 is PASS, 1 is FAIL, 2 is a usage or parse error.

use std::collections::BTreeMap;
use std::process::ExitCode;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_MANIFEST: u32 = 24;
const SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const PE32_PLUS: u16 = 0x20B;

struct Image<'a> {
    bytes: &'a [u8],
    sections: Vec<(u32, u32, u32)>,
}

impl<'a> Image<'a> {
    fn u16(&self, at: usize) -> Result<u16, String> {
        self.bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or_else(|| format!("truncated image reading u16 at {at:#x}"))
    }

    fn u32(&self, at: usize) -> Result<u32, String> {
        self.bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| format!("truncated image reading u32 at {at:#x}"))
    }

    fn rva_to_offset(&self, rva: u32) -> Option<usize> {
        self.sections
            .iter()
            .find(|&&(vaddr, span, _)| rva >= vaddr && rva - vaddr < span)
            .map(|&(vaddr, _, raw)| (raw + (rva - vaddr)) as usize)
    }

    fn c_str(&self, at: usize) -> Result<String, String> {
        let tail = self.bytes.get(at..).ok_or("string offset out of range")?;
        let end = tail
            .iter()
            .position(|&b| b == 0)
            .ok_or("unterminated string")?;
        Ok(String::from_utf8_lossy(&tail[..end]).into_owned())
    }
}

#[derive(Default)]
struct Report {
    manifest: Vec<String>,
    crt: Vec<String>,
    subsystem: Vec<String>,
    icon: Vec<String>,
}

fn walk_resources(
    img: &Image<'_>,
    base: usize,
    dir: usize,
    top: Option<u32>,
    depth: u8,
    counts: &mut BTreeMap<u32, usize>,
) -> Result<(), String> {
    if depth > 3 {
        return Err("resource directory nests deeper than three levels".into());
    }
    let entries = usize::from(img.u16(dir + 12)?) + usize::from(img.u16(dir + 14)?);
    for i in 0..entries {
        let entry = dir + 16 + i * 8;
        let name = img.u32(entry)?;
        let data = img.u32(entry + 4)?;
        // Named types never match the numeric ids the gate checks.
        let id = if name & 0x8000_0000 == 0 {
            name
        } else {
            u32::MAX
        };
        let ty = top.unwrap_or(id);
        if data & 0x8000_0000 != 0 {
            let child = base + (data & 0x7FFF_FFFF) as usize;
            walk_resources(img, base, child, Some(ty), depth + 1, counts)?;
        } else {
            *counts.entry(ty).or_default() += 1;
        }
    }
    Ok(())
}

fn inspect(bytes: &[u8], expect_icon: bool) -> Result<Report, String> {
    if bytes.get(..2) != Some(b"MZ") {
        return Err("not an MZ executable".into());
    }
    let mut img = Image {
        bytes,
        sections: Vec::new(),
    };
    let pe = img.u32(0x3C)? as usize;
    if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err("not a PE executable".into());
    }
    let sections = usize::from(img.u16(pe + 6)?);
    let opt_size = usize::from(img.u16(pe + 20)?);
    let opt = pe + 24;
    if img.u16(opt)? != PE32_PLUS {
        return Err("expected a PE32+ (x86-64) image".into());
    }
    let subsystem = img.u16(opt + 68)?;
    let data_dirs = opt + 112;

    println!("sections ({sections}):");
    for i in 0..sections {
        let s = opt + opt_size + i * 40;
        let name = bytes.get(s..s + 8).map_or_default(|n| {
            String::from_utf8_lossy(n)
                .trim_end_matches('\0')
                .to_string()
        });
        let (vsize, vaddr, raw_size, raw_ptr) = (
            img.u32(s + 8)?,
            img.u32(s + 12)?,
            img.u32(s + 16)?,
            img.u32(s + 20)?,
        );
        img.sections.push((vaddr, vsize.max(raw_size), raw_ptr));
        println!("  {name:8} vsize={vsize:#010x} vaddr={vaddr:#010x} rawsize={raw_size}");
    }

    let mut report = Report::default();

    let (rsrc_rva, rsrc_size) = (img.u32(data_dirs + 16)?, img.u32(data_dirs + 20)?);
    println!("resource directory: RVA={rsrc_rva:#x} size={rsrc_size}");
    let mut counts = BTreeMap::new();
    if rsrc_rva != 0 && rsrc_size != 0 {
        let base = img
            .rva_to_offset(rsrc_rva)
            .ok_or("resource RVA outside every section")?;
        walk_resources(&img, base, base, None, 0, &mut counts)?;
        println!("resource types present: {counts:?}");
    }
    let count = |t| counts.get(&t).copied().unwrap_or(0);
    if count(RT_MANIFEST) > 0 {
        report.manifest.push(format!(
            "RT_MANIFEST present ({} entries)",
            count(RT_MANIFEST)
        ));
    }
    if expect_icon && (count(RT_ICON) == 0 || count(RT_GROUP_ICON) == 0) {
        report.icon.push(format!(
            "--expect-icon: RT_ICON x{}, RT_GROUP_ICON x{}",
            count(RT_ICON),
            count(RT_GROUP_ICON)
        ));
    }

    let import_rva = img.u32(data_dirs + 8)?;
    let mut dlls = Vec::new();
    if import_rva != 0 {
        let mut desc = img
            .rva_to_offset(import_rva)
            .ok_or("import RVA outside every section")?;
        loop {
            let name_rva = img.u32(desc + 12)?;
            if name_rva == 0 {
                break;
            }
            let at = img
                .rva_to_offset(name_rva)
                .ok_or("import name outside every section")?;
            dlls.push(img.c_str(at)?);
            desc += 20;
        }
    }
    println!("imports ({}): {}", dlls.len(), dlls.join(", "));
    for dll in &dlls {
        let low = dll.to_ascii_lowercase();
        if low.contains("vcruntime") || low.contains("msvcp") || low.starts_with("api-ms-win-crt") {
            report.crt.push(format!("dynamic CRT import: {dll}"));
        }
    }

    if subsystem != SUBSYSTEM_WINDOWS_GUI {
        report.subsystem.push(format!(
            "subsystem is {subsystem}, expected 2 (WINDOWS_GUI)"
        ));
    }
    Ok(report)
}

fn verdict(label: &str, errors: &[String]) -> bool {
    if errors.is_empty() {
        println!("{label}: PASS");
        true
    } else {
        for e in errors {
            println!("{label}: FAIL — {e}");
        }
        false
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let manifest_only = args.iter().any(|a| a == "--manifest-only");
    let expect_icon = args.iter().any(|a| a == "--expect-icon");
    let paths: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let [path] = paths.as_slice() else {
        eprintln!("usage: pe_gate [--manifest-only] [--expect-icon] <path-to-exe>");
        return ExitCode::from(2);
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };
    println!("file: {path} ({} bytes)", bytes.len());
    println!("sha256: {}", pico_core::core::sha256::sha256_hex(&bytes));
    let report = match inspect(&bytes, expect_icon) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("parse error: {e}");
            return ExitCode::from(2);
        }
    };
    let manifest_ok = verdict("manifest", &report.manifest);
    let crt_ok = verdict("static CRT", &report.crt);
    let gui_ok = verdict("subsystem", &report.subsystem);
    let icon_ok = verdict("icon", &report.icon);
    let pass = if manifest_only {
        manifest_ok
    } else {
        manifest_ok && crt_ok && gui_ok && icon_ok
    };
    println!("GATE: {}", if pass { "PASS" } else { "FAIL" });
    if pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
