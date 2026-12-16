use std::path::{Path, PathBuf};

use crate::output_style::Colorize;
use similar::{ChangeTag, TextDiff};

use carina_core::config_loader::{find_crn_files_in_dir, find_crn_files_recursive};
use carina_core::formatter::{self, FormatConfig};
use carina_core::paths::ResolvedPath;

use crate::error::AppError;

/// Controls how formatting changes are applied and reported.
#[derive(Debug, Eq, PartialEq)]
pub enum FmtMode {
    /// Rewrites files in place.
    Write,
    /// Implements `--diff`: prints diffs, writes nothing, and exits 0 for formatting changes.
    Preview,
    /// Implements `--check`: writes nothing, fails on formatting changes, and may print diffs.
    Check { show_diff: bool },
}

impl FmtMode {
    /// Selects a formatting mode from the command-line flags, with `--check` taking precedence.
    pub fn from_flags(check: bool, diff: bool) -> Self {
        match (check, diff) {
            (false, false) => Self::Write,
            (false, true) => Self::Preview,
            (true, false) => Self::Check { show_diff: false },
            (true, true) => Self::Check { show_diff: true },
        }
    }

    fn print_diff_if_requested(
        &self,
        color_mode: crate::output_style::ColorMode,
        file: &Path,
        original: &str,
        formatted: &str,
    ) {
        match self {
            Self::Write | Self::Check { show_diff: false } => {}
            Self::Preview | Self::Check { show_diff: true } => {
                print_diff(color_mode, file, original, formatted);
            }
        }
    }

    fn write_file_if_requested(
        &self,
        color_mode: crate::output_style::ColorMode,
        file: &ResolvedPath,
        label: &Path,
        formatted: &str,
    ) -> Result<(), AppError> {
        match self {
            Self::Write => {
                file.atomic_replace(formatted.as_bytes())
                    .map_err(|e| format!("Failed to write {}: {}", label.display(), e))?;
                println!("{} {}", "Formatted:".green(color_mode), label.display());
                Ok(())
            }
            Self::Preview | Self::Check { .. } => Ok(()),
        }
    }
}

/// Format `.crn` files using only each file's contents.
pub fn run_fmt(
    color_mode: crate::output_style::ColorMode,
    path: &Path,
    mode: FmtMode,
    recursive: bool,
) -> Result<(), AppError> {
    let root = ResolvedPath::new(path).map_err(|error| AppError::Config(error.to_string()))?;
    if root.is_file() {
        return Err(AppError::Config(format!(
            "expected directory, got file: {}",
            path.display()
        )));
    }

    let config = FormatConfig::default();
    let files = if recursive {
        find_crn_files_recursive(&root)?
    } else {
        find_crn_files_in_dir(&root)?
    };

    if files.is_empty() {
        println!("{}", "No .crn files found.".yellow(color_mode));
        return Ok(());
    }

    let mut needs_formatting = Vec::new();
    let mut errors = Vec::new();

    for file in &files {
        // Listing spelling belongs to the CLI argument; it is never used for IO.
        let label = path.join(
            file.display()
                .relative_to(root.display())
                .unwrap_or_else(|| file.display().to_string()),
        );
        let content = file
            .read_to_string()
            .map_err(|e| format!("Failed to read {}: {}", label.display(), e))?;

        match formatter::format(&content, &config) {
            Ok(formatted) => {
                if content != formatted {
                    needs_formatting.push((label.clone(), content.clone(), formatted.clone()));

                    mode.print_diff_if_requested(color_mode, &label, &content, &formatted);
                    mode.write_file_if_requested(color_mode, file, &label, &formatted)?;
                }
            }
            Err(e) => {
                errors.push((label.clone(), e.to_string()));
            }
        }
    }

    // Print summary
    match mode {
        FmtMode::Check { .. } => {
            if needs_formatting.is_empty() && errors.is_empty() {
                println!("{}", "All files are properly formatted.".green(color_mode));
                Ok(())
            } else {
                if !needs_formatting.is_empty() {
                    println!(
                        "{}",
                        "The following files need formatting:".yellow(color_mode)
                    );
                    for (file, _, _) in &needs_formatting {
                        println!("  {}", file.display());
                    }
                }
                for (file, err) in &errors {
                    eprintln!("{} {}: {}", "Error:".red(color_mode), file.display(), err);
                }
                Err(AppError::Validation(
                    "Some files are not properly formatted".to_string(),
                ))
            }
        }
        FmtMode::Preview => {
            report_formatting_errors(color_mode, &errors)?;
            let count = needs_formatting.len();
            if count > 0 {
                println!(
                    "{}",
                    format!("{} file(s) would be reformatted.", count)
                        .yellow(color_mode)
                        .bold(color_mode)
                );
            } else {
                println!(
                    "{}",
                    "All files are already properly formatted.".green(color_mode)
                );
            }
            Ok(())
        }
        FmtMode::Write => {
            report_formatting_errors(color_mode, &errors)?;
            let count = needs_formatting.len();
            if count > 0 {
                println!(
                    "{}",
                    format!("Formatted {} file(s).", count)
                        .green(color_mode)
                        .bold(color_mode)
                );
            } else {
                println!(
                    "{}",
                    "All files are already properly formatted.".green(color_mode)
                );
            }
            Ok(())
        }
    }
}

fn report_formatting_errors(
    color_mode: crate::output_style::ColorMode,
    errors: &[(PathBuf, String)],
) -> Result<(), AppError> {
    if errors.is_empty() {
        return Ok(());
    }

    for (file, err) in errors {
        eprintln!("{} {}: {}", "Error:".red(color_mode), file.display(), err);
    }
    Err(AppError::Validation(
        "Some files had formatting errors".to_string(),
    ))
}

fn print_diff(
    color_mode: crate::output_style::ColorMode,
    file: &Path,
    original: &str,
    formatted: &str,
) {
    println!(
        "\n{} {}:",
        "Diff for".cyan(color_mode).bold(color_mode),
        file.display()
    );

    let diff = TextDiff::from_lines(original, formatted);
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => "-".red(color_mode),
            ChangeTag::Insert => "+".green(color_mode),
            ChangeTag::Equal => " ".normal(color_mode),
        };
        print!("{}{}", sign, change);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_mode_from_flags_covers_all_combinations() {
        assert_eq!(FmtMode::from_flags(false, false), FmtMode::Write);
        assert_eq!(FmtMode::from_flags(false, true), FmtMode::Preview);
        assert_eq!(
            FmtMode::from_flags(true, false),
            FmtMode::Check { show_diff: false }
        );
        assert_eq!(
            FmtMode::from_flags(true, true),
            FmtMode::Check { show_diff: true }
        );
    }

    #[test]
    fn file_path_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("main.crn");
        std::fs::write(&file, "provider example {}\n").unwrap();

        let error = run_fmt(
            crate::output_style::ColorMode::Plain,
            &file,
            FmtMode::Write,
            false,
        )
        .expect_err("a file path must be rejected");

        assert!(error.to_string().contains("expected directory, got file"));
    }
}
