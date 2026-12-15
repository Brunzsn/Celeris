use levitas_executor::Interpreter;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct TestOutcome {
    pub name: String,
    pub path: PathBuf,
    pub passed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct TestReport {
    pub outcomes: Vec<TestOutcome>,
}

impl TestReport {
    pub fn passed(&self) -> usize {
        self.outcomes.iter().filter(|o| o.passed).count()
    }

    pub fn failed(&self) -> usize {
        self.outcomes.iter().filter(|o| !o.passed).count()
    }

    pub fn total(&self) -> usize {
        self.outcomes.len()
    }

    pub fn all_passed(&self) -> bool {
        self.failed() == 0
    }
}

/// Run each test file in its own fresh interpreter environment.
pub fn run_files(files: &[PathBuf], filter: Option<&str>) -> TestReport {
    run_files_with_root(files, filter, None)
}

/// Run each test file with an explicit project root for imports
/// (SPEC 12.5: imports resolve from the project root).
pub fn run_files_with_root(files: &[PathBuf], filter: Option<&str>, root: Option<&Path>) -> TestReport {
    let mut outcomes = Vec::new();
    for path in files {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("test")
            .to_string();
        if let Some(pattern) = filter {
            if !name.contains(pattern) {
                continue;
            }
        }
        outcomes.push(run_file_with_root(path, name, root));
    }
    TestReport { outcomes }
}

pub fn run_file(path: &Path, name: String) -> TestOutcome {
    run_file_with_root(path, name, None)
}

pub fn run_file_with_root(path: &Path, name: String, root: Option<&Path>) -> TestOutcome {
    let result = (|| -> Result<(), String> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read '{}': {}", path.display(), e))?;
        let stmts = levitas_syntax::parse_source(&source).map_err(|e| e.to_string())?;
        let mut interp = Interpreter::new();
        if let Some(root) = root {
            interp.set_project_root(root.to_path_buf());
        }
        interp.set_host_async_driver(Some(std::sync::Arc::new(levitas_core::LazyTimerDriver::new())));
        interp.register_bundled_modules().map_err(|e| e)?;
        interp.run(&stmts).map_err(|e| e.to_string())?;
        Ok(())
    })();
    match result {
        Ok(()) => TestOutcome { name, path: path.to_path_buf(), passed: true, error: None },
        Err(error) => TestOutcome { name, path: path.to_path_buf(), passed: false, error: Some(error) },
    }
}
