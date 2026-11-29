//! Translate Procfile entries into an OxidePM config without running them.

use anyhow::{anyhow, bail, Context, Result};
use oxidepm_core::validate::check_app_name;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::cli::ImportProcfileArgs;

const MAX_PROCFILE_BYTES: usize = 64 * 1024;
const CONFIG_NAME: &str = "oxidepm.config.toml";

#[derive(Serialize)]
struct ImportedConfig<'a> {
    apps: Vec<ImportedApp<'a>>,
}

#[derive(Serialize)]
struct ImportedApp<'a> {
    name: String,
    mode: &'static str,
    binary: &'static str,
    args: [&'a str; 2],
    cwd: &'a str,
    tags: [&'a str; 1],
    port: u16,
    kill_timeout: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_file: Option<&'static str>,
    env: BTreeMap<&'static str, String>,
}

struct ProcfileEntry<'a> {
    line: usize,
    name: &'a str,
    command: String,
}

pub fn execute(args: ImportProcfileArgs) -> Result<()> {
    let path = match args.path {
        Some(path) => path,
        None => default_procfile()?,
    };
    let file_name = path
        .file_name()
        .with_context(|| format!("Expected a Procfile path, got {}", path.display()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = parent
        .canonicalize()
        .with_context(|| format!("Could not resolve Procfile directory {}", parent.display()))?;
    let cwd = dir.to_str().context("Procfile directory must be UTF-8")?;
    let project = args
        .project
        .as_deref()
        .or_else(|| dir.file_name().and_then(|name| name.to_str()))
        .context("Could not derive a project name. Set it with --project")?;
    check_app_name(project)
        .map_err(|err| anyhow!("Invalid project name ({err}). Set it with --project"))?;

    let path = dir.join(file_name);
    let content = read_procfile(&path).with_context(|| format!("Reading {}", path.display()))?;
    let entries =
        parse_procfile(&content).with_context(|| format!("Parsing {}", path.display()))?;
    let base = args.port.unwrap_or(if file_name == "Procfile.dev" {
        3000
    } else {
        5000
    });
    let env_file = dir.join(".env").is_file().then_some(".env");
    let mut apps = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let name = format!("{project}-{}", entry.name);
        check_app_name(&name).map_err(|err| anyhow!("line {}: {err}", entry.line))?;
        let port = u16::try_from(usize::from(base) + 100 * index).map_err(|_| {
            anyhow!(
                "line {}: assigned port exceeds 65535. Choose a lower --port",
                entry.line
            )
        })?;
        apps.push(ImportedApp {
            name,
            mode: "cmd",
            binary: "/bin/sh",
            args: ["-c", &entry.command],
            cwd,
            tags: [project],
            port,
            kill_timeout: 10_000,
            env_file,
            env: BTreeMap::from([("PORT", port.to_string())]),
        });
    }
    let toml = toml::to_string_pretty(&ImportedConfig { apps })?;
    if args.stdout {
        io::stdout().lock().write_all(toml.as_bytes())?;
        return Ok(());
    }
    if file_name == CONFIG_NAME {
        bail!("The output config would replace the input Procfile");
    }

    let config_path = dir.join(CONFIG_NAME);
    write_config(&dir, &config_path, &toml, args.force)?;
    let start = format!(
        "oxidepm start '{}'",
        config_path.to_string_lossy().replace('\'', "'\\''")
    );
    let status = "oxidepm status";
    let restart = format!("oxidepm restart @{project}");
    let stop = format!("oxidepm stop @{project}");
    if crate::output::is_json_mode() {
        println!(
            "{}",
            serde_json::json!({"path": config_path, "next": [&start, status, &restart, &stop]})
        );
    } else {
        println!(
            "Wrote {}\n\n  {start}\n  {status}\n  {restart}\n  {stop}",
            config_path.display()
        );
    }
    Ok(())
}

fn default_procfile() -> Result<PathBuf> {
    let dev = PathBuf::from("Procfile.dev");
    match fs::symlink_metadata(&dev) {
        Ok(_) => Ok(dev),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathBuf::from("Procfile")),
        Err(err) => Err(err).context("Could not check for Procfile.dev"),
    }
}

fn read_procfile(path: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                anyhow!("Procfile must not be a symbolic link")
            } else {
                err.into()
            }
        })?;
    if !file.metadata()?.is_file() {
        bail!("Procfile must be a regular file");
    }

    let mut bytes = Vec::new();
    file.take((MAX_PROCFILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PROCFILE_BYTES {
        let line = line_at(&bytes[..MAX_PROCFILE_BYTES]);
        bail!("line {line}: Procfile exceeds 64 KiB");
    }
    String::from_utf8(bytes).map_err(|err| {
        let line = line_at(&err.as_bytes()[..err.utf8_error().valid_up_to()]);
        anyhow!("line {line}: Procfile must be UTF-8")
    })
}

fn line_at(prefix: &[u8]) -> usize {
    1 + prefix.iter().filter(|&&byte| byte == b'\n').count()
}

fn parse_procfile(content: &str) -> Result<Vec<ProcfileEntry<'_>>> {
    let mut entries = Vec::new();
    let mut names = HashSet::new();
    for (index, text) in content.lines().enumerate() {
        let line = index + 1;
        let text = text.trim_start_matches([' ', '\t']);
        if text.trim().is_empty() || text.starts_with('#') {
            continue;
        }
        let (name, command) = text
            .split_once(':')
            .with_context(|| format!("line {line}: expected name: command"))?;
        let name = name.trim();
        check_app_name(name).map_err(|err| anyhow!("line {line}: {err}"))?;
        if !names.insert(name) {
            bail!("line {line}: duplicate process name '{name}'");
        }
        let command = command.trim_start_matches([' ', '\t']);
        if command.trim().is_empty() {
            bail!("line {line}: empty command for '{name}'");
        }
        if command.contains('\0') {
            bail!("line {line}: command for '{name}' contains NUL");
        }
        entries.push(ProcfileEntry {
            line,
            name,
            command: shell_command(command),
        });
    }
    if entries.is_empty() {
        bail!("Procfile has no process entries");
    }
    Ok(entries)
}

fn shell_command(command: &str) -> String {
    // Assignments, shell syntax and builtins that act on the current shell need that shell.
    const SHELL_WORDS: &[&str] = &[
        "!", ".", "{", "}", ":", "alias", "bg", "break", "case", "cd", "command", "continue", "do",
        "done", "elif", "else", "esac", "eval", "exec", "exit", "export", "fc", "fg", "fi", "for",
        "getopts", "hash", "if", "in", "jobs", "local", "read", "readonly", "return", "set",
        "shift", "then", "times", "trap", "type", "ulimit", "umask", "unalias", "unset", "until",
        "wait", "while",
    ];
    let first = command
        .split_ascii_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(['\'', '"']);
    if has_shell_operator(command)
        || first.contains('=')
        || first.starts_with(['-', '#'])
        || SHELL_WORDS.contains(&first)
    {
        command.to_owned()
    } else {
        format!("exec {command}")
    }
}

fn has_shell_operator(command: &str) -> bool {
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (None, '\'' | '"') => quote = Some(ch),
            (_, '`') => return true,
            (_, '$') if chars.as_str().starts_with('(') => return true,
            (None, ';' | '&' | '|' | '<' | '>' | '(' | ')') => return true,
            _ => {}
        }
    }
    false
}

fn write_config(dir: &Path, path: &Path, toml: &str, force: bool) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("Could not create a temporary config in {}", dir.display()))?;
    temp.write_all(toml.as_bytes())
        .context("Could not write config")?;
    let result = if force {
        temp.persist(path)
    } else {
        temp.persist_noclobber(path)
    };
    match result {
        Ok(_) => Ok(()),
        Err(err) if !force && err.error.kind() == io::ErrorKind::AlreadyExists => {
            bail!(
                "{} already exists. Use --force to replace it",
                path.display()
            );
        }
        Err(err) => Err(err).with_context(|| format!("Could not write {}", path.display())),
    }
}
