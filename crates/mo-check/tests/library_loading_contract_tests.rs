#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use mo_base::{DiagBag, SourceError, SourceMap};
use mo_check::{
    LibraryMode, LoadOptions, ModuleSet, check_program, load_bundle_with_template,
    load_program_path,
};
use mo_def::ErrorCode;

struct LibraryFixture(PathBuf);

impl LibraryFixture {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("mo-check-library-bundle-{pid}-{id}"));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn write(&self, relative: &str, contents: &str) -> io::Result<PathBuf> {
        let path = self.0.join(relative);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&path, contents)?;
        Ok(path)
    }
}

impl Drop for LibraryFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn directory_options(path: &Path) -> LoadOptions {
    LoadOptions {
        library: LibraryMode::Directory(path.to_path_buf()),
        ..LoadOptions::default()
    }
}

fn bundle_sources(entries: &[(&str, &str)]) -> Result<SourceMap, SourceError> {
    let mut sources = SourceMap::new();
    for (path, contents) in entries {
        sources.add_bytes(path.as_bytes(), contents.as_bytes())?;
    }
    Ok(sources)
}

fn assert_refused(
    set: Option<ModuleSet>,
    diags: &DiagBag,
    code: ErrorCode,
    message: &str,
    label: &str,
) {
    assert!(set.is_none());
    let items = diags.items();
    assert_eq!(items.len(), 1, "{items:?}");
    let diagnostic = &items[0];
    assert_eq!(diagnostic.code, code);
    assert_eq!(diagnostic.message.as_str_lossy(), message);
    assert_eq!(
        diagnostic
            .primary
            .text
            .as_ref()
            .map(|text| text.as_str_lossy())
            .as_deref(),
        Some(label),
    );
}

#[test]
fn template_bundles_check_supplied_sources_against_the_directory_library()
-> Result<(), Box<dyn Error>> {
    let fixture = LibraryFixture::new()?;
    let entry = fixture.write(
        "app/main.mo",
        "module Main\nuse ReportDep.Value\nuse StudyTools.Reporting\nfn main() : Int\n  Reporting.summary() + Value.original()\nend\n",
    )?;
    fixture.write(
        "app/mo.toml",
        "[package]\nname = \"report-app\"\n[dependencies]\nreport_dep = { path = \"../report-dep\" }\n",
    )?;
    fixture.write("report-dep/mo.toml", "[package]\nname = \"report-dep\"\n")?;
    fixture.write(
        "report-dep/src/value.mo",
        "module Value\nexpose original\nfn original() : Int\n  2\nend\n",
    )?;
    fixture.write(
        "lib/study-tools/reporting.mo",
        "module StudyTools.Reporting\nexpose summary\nfn summary() : Int\n  1\nend\n",
    )?;
    let options = directory_options(&fixture.0.join("lib"));
    let mut original_sources = SourceMap::new();
    let mut original_diags = DiagBag::new();
    let template = load_program_path(&mut original_sources, &entry, &options, &mut original_diags)
        .ok_or_else(|| io::Error::other(format!("{:?}", original_diags.items())))?;
    assert!(!original_diags.has_any(), "{:?}", original_diags.items());

    let mut sources = bundle_sources(&[
        (
            "main.mo",
            "module Main\nuse ReportDep.Value\nuse StudyTools.Reporting\nfn main() : Int\n  Reporting.summary() + Value.revised()\nend\n",
        ),
        (
            "value.mo",
            "module Value\nexpose revised\nfn revised() : Int\n  3\nend\n",
        ),
    ])?;
    let mut diags = DiagBag::new();
    let program = load_bundle_with_template(&mut sources, Some(&template), &options, &mut diags)
        .and_then(|modules| check_program(Some(&sources), modules, &mut diags));
    assert!(program.is_some() && !diags.has_any(), "{:?}", diags.items());
    Ok(())
}

#[test]
fn directory_bundles_defer_on_use_library_module_validation() -> Result<(), Box<dyn Error>> {
    let fixture = LibraryFixture::new()?;
    fixture.write("lib/regex.mo", "module Other\n")?;
    fixture.write("lib/notes.txt", "This is a library note.")?;
    let options = directory_options(&fixture.0.join("lib"));
    let mut sources = bundle_sources(&[("main.mo", "module Main\n")])?;
    let mut diags = DiagBag::new();
    let modules = load_bundle_with_template(&mut sources, None, &options, &mut diags);
    assert!(modules.is_some() && !diags.has_any(), "{:?}", diags.items());

    let mut sources = bundle_sources(&[("main.mo", "module Main\nuse Regex\n")])?;
    let mut diags = DiagBag::new();
    let modules = load_bundle_with_template(&mut sources, None, &options, &mut diags);
    assert_refused(
        modules,
        &diags,
        ErrorCode::ModuleName,
        "the module's name doesn't match its file",
        "Regex",
    );
    Ok(())
}

#[test]
fn directory_bundles_refuse_misnamed_eager_module_and_file_as_root() -> Result<(), Box<dyn Error>> {
    let fixture = LibraryFixture::new()?;
    let library_file = fixture.write("lib/tools/reports.mo", "module Tools.Summaries\n")?;
    let options = directory_options(&fixture.0.join("lib"));
    let mut sources = bundle_sources(&[("main.mo", "module Main\n")])?;
    let mut diags = DiagBag::new();
    let modules = load_bundle_with_template(&mut sources, None, &options, &mut diags);
    assert_refused(
        modules,
        &diags,
        ErrorCode::ModuleName,
        "the module's name doesn't match its file",
        "tools/summaries.mo",
    );

    let mut sources = bundle_sources(&[("main.mo", "module Main\n")])?;
    let mut diags = DiagBag::new();
    let options = directory_options(&library_file);
    let modules = load_bundle_with_template(&mut sources, None, &options, &mut diags);
    assert_refused(
        modules,
        &diags,
        ErrorCode::LibraryUnreadable,
        "the library folder can't be inspected",
        &library_file.to_string_lossy(),
    );
    Ok(())
}
