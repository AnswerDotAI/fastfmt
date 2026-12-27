use fastfmt::{candidates, fastfmt, guarded_config, import_paths, rustfmt_max_width, shorten_paths, Candidate, FileUses, Location};
use rgapi::{FindOptions, WalkOptions};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, io, iter, thread};

const USAGE: &str = "usage: cargo fastfmt [--check] [--width N] [PATH ...]
       cargo fastfmt shorten IMPORTS_FILE [--check] [--width N] [PATH ...]
       cargo fastfmt candidates [--json] [PATH ...]";

enum Mode { Format { check: bool, width: Option<usize>, imports: Option<PathBuf> }, Candidates { json: bool } }

#[derive(Clone)]
struct Config { edition: String, join_comments: bool }

impl Default for Config { fn default() -> Self { Self { edition: "2021".into(), join_comments: false } } }

fn in_file<E: Display>(path: &Path) -> impl Fn(E) -> String + '_ { move |e| format!("{}: {e}", path.display()) }

fn at(f: &FileUses, loc: Location) -> String { format!("{}:{loc}", f.file.display()) }

fn print_candidates(rows: &[Candidate], json: bool) {
    if json {
        let output: Vec<_> = rows.iter().map(|c| {
            let locations: Vec<_> = c.files.iter()
        .map(|f| json!({"file": f.file, "uses": f.uses, "modules": f.modules, "example": at(f, f.example), "conflict": f.conflict.map(|l| at(f, l))}))
        .collect();
            json!({"path": c.path, "uses": c.uses, "modules": c.modules, "max_file": c.max_file, "files": locations, "shared_name": c.shared_name})
        }).collect();
        println!("{}", serde_json::to_string_pretty(&output).unwrap());
        return;
    }
    let width = rows.iter().map(|c| c.path.chars().count()).fold(4, usize::max);
    println!("uses  modules  max/file  {:width$}  files (uses)", "path");
    for c in rows {
        let locations: Vec<_> = c.files.iter().map(|f| {
            let conflict = f.conflict.map_or(String::new(), |l| format!(" [conflict: {}]", at(f, l)));
            format!("{} ({}){conflict}", at(f, f.example), f.uses)
        }).collect();
        let note = if c.shared_name { " [shared short name]" } else { "" };
        println!("{:>4}  {:>7}  {:>8}  {:width$}  {}{note}", c.uses, c.modules, c.max_file, c.path, locations.join(", "));
    }
}

fn join_comments_setting(metadata: &Value, default: bool) -> Result<bool, String> {
    let setting = &metadata["fastfmt"]["join_comments"];
    if setting.is_null() { Ok(default) } else { setting.as_bool().ok_or("fastfmt.join_comments must be a boolean".into()) }
}

/// The nearest directory at or above `path` that holds a `Cargo.toml`.
fn package_dir(path: &Path) -> Option<&Path> { path.ancestors().find(|p| p.join("Cargo.toml").is_file()) }

/// Let Cargo resolve editions and metadata, caching every package in its response.
fn config_for(canon: &Path, configs: &mut HashMap<PathBuf, Config>) -> Result<Config, String> {
    let Some(dir) = package_dir(canon) else { return Ok(Config::default()) };
    let manifest = dir.join("Cargo.toml");
    if let Some(config) = configs.get(&manifest) { return Ok(config.clone()); }
    let out = Command::new("cargo").args(["metadata", "--no-deps", "--offline", "--format-version", "1", "--manifest-path"]).arg(&manifest).output()
        .map_err(|e| format!("failed to run cargo metadata: {e}"))?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).into_owned()); }
    let metadata: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid cargo metadata: {e}"))?;
    let workspace = Config { join_comments: join_comments_setting(&metadata["metadata"], false)?, ..Config::default() };
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let manifest = Path::new(package["manifest_path"].as_str().unwrap()).canonicalize().map_err(|e| e.to_string())?;
        let join_comments = join_comments_setting(&package["metadata"], workspace.join_comments)?;
        configs.insert(manifest, Config { edition: package["edition"].as_str().unwrap().into(), join_comments });
    }
    // A virtual workspace manifest owns no package: this is a standalone file.
    Ok(configs.entry(manifest).or_insert(workspace).clone())
}

/// The `rustfmt.toml` that rustfmt reads for `canon`'s package, searching up to the repository root, or a new one in the package directory.
fn config_path(canon: &Path) -> PathBuf {
    let dir = canon.parent().unwrap();
    let package = package_dir(dir).unwrap_or(dir);
    let repo = package.ancestors().find(|p| p.join(".git").exists()).unwrap_or(package);
    let mut configs = package.ancestors().take_while(|p| p.starts_with(repo)).map(|p| p.join("rustfmt.toml"));
    configs.find(|p| p.is_file()).unwrap_or_else(|| package.join("rustfmt.toml"))
}

/// Ensure ordinary rustfmt is disabled for each target project. Returns paths which needed an update; in check mode they are reported but left untouched.
fn guard_rustfmt(configs: BTreeMap<PathBuf, io::Result<String>>, check: bool) -> Result<Vec<PathBuf>, String> {
    let mut dirty = vec![];
    for (path, read) in configs {
        if rgapi::is_ignored(&path).map_err(|e| e.to_string())? { continue; }
        let old = match read { Ok(s) => s, Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(), Err(e) => return Err(in_file(&path)(e)) };
        let new = guarded_config(&old);
        if new == old { continue; }
        dirty.push(path.clone());
        if !check { fs::write(&path, new).map_err(in_file(&path))? }
    }
    Ok(dirty)
}

/// Apply `f` to each item on all cores, since most of the time goes to one rustfmt process per file. Results keep their order.
fn parallel<'a, T: Sync, R: Send>(items: &'a [T], f: impl Fn(&'a T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism().map_or(1, usize::from).min(items.len());
    let work = || {
        iter::from_fn(|| {
            let i = next.fetch_add(1, Ordering::Relaxed);
            items.get(i).map(|item| (i, f(item)))
        }).collect::<Vec<_>>()
    };
    let mut out: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, result)| result).collect()
}

fn parse_args() -> Result<Option<(Mode, Vec<PathBuf>)>, String> {
    let mut args = env::args().skip(1).peekable();
    args.next_if_eq("fastfmt"); // invoked as `cargo fastfmt`
    let sub = args.next_if(|a| matches!(a.as_str(), "shorten" | "candidates"));
    let is_candidates = sub.as_deref() == Some("candidates");
    let (mut check, mut json, mut width, mut paths) = (false, false, None, Vec::<PathBuf>::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" if is_candidates => json = true,
            "--check" if !is_candidates => check = true,
            "--width" if !is_candidates => {
                width = Some(args.next().and_then(|w| w.parse().ok()).filter(|w| *w > 0).ok_or("--width requires a positive integer")?);
            }
            a if a.starts_with('-') => return Err(USAGE.into()),
            _ => paths.push(a.into()),
        }
    }
    let mode = if is_candidates { Mode::Candidates { json } } else {
        let imports = if sub.as_deref() == Some("shorten") { if paths.is_empty() { return Err(USAGE.into()); } Some(paths.remove(0)) } else { None };
        Mode::Format { check, width, imports }
    };
    if paths.is_empty() { paths.push(".".into()) }
    Ok(Some((mode, paths)))
}

fn discover(paths: Vec<PathBuf>) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let walk = WalkOptions { roots: paths, exts: vec!["rs".into()], skip_dirs: vec!["target".into()], ..Default::default() };
    let opts = FindOptions { walk, links: false, walk_root_links: true, ..Default::default() };
    let mut raw: Vec<PathBuf> =
        rgapi::find_paths(&opts).map_err(|e| e.to_string())?.into_iter().map(|p| p.strip_prefix(&cwd).map(Path::to_path_buf).unwrap_or(p)).collect();
    raw.sort();
    let (mut seen, mut files) = (HashSet::new(), vec![]);
    for f in raw { let canon = f.canonicalize().map_err(in_file(&f))?; if seen.insert(canon.clone()) { files.push((f, canon)); } }
    Ok(files)
}

fn run() -> Result<i32, String> {
    let Some((mode, paths)) = parse_args()? else { println!("{USAGE}"); return Ok(0); };
    match mode {
        Mode::Candidates { json } => {
            let files = discover(paths)?;
            let sources = files.iter().map(|(f, _)| Ok((f, fs::read_to_string(f).map_err(in_file(f))?))).collect::<Result<Vec<_>, String>>()?;
            print_candidates(&candidates(sources)?, json);
            Ok(0)
        }
        Mode::Format { check, width, imports } => {
            let imports = imports.map(|file| {
                let src = fs::read_to_string(&file).map_err(in_file(&file))?;
                import_paths(&src).map_err(|e| format!("{}:{e}", file.display()))
            }).transpose()?;
            let files = discover(paths)?;
            let (mut configs, mut rustfmt_configs) = (HashMap::new(), BTreeMap::new());
            let jobs = files.iter().map(|(f, canon)| {
                let config = config_for(canon, &mut configs).map_err(|e| format!("{}:{e}", f.display()))?;
                let cfg_path = config_path(canon);
                let cfg_src = rustfmt_configs.entry(cfg_path.clone()).or_insert_with(|| fs::read_to_string(&cfg_path));
                let w = width.unwrap_or_else(|| rustfmt_max_width(cfg_src.as_deref().unwrap_or("")));
                Ok((f, config, w))
            }).collect::<Result<Vec<_>, String>>()?;
            let plans = parallel(&jobs, |(f, config, w)| {
                let src = fs::read_to_string(f).map_err(in_file(f))?;
                let input = match &imports { Some(imports) => shorten_paths(&src, imports), None => Ok(src.clone()) };
                let new = input.and_then(|input| fastfmt(&input, &config.edition, *w, config.join_comments)).map_err(|e| format!("{}:{e}", f.display()))?;
                Ok((new != src).then_some((f, new)))
            });
            let changes: Vec<_> = plans.into_iter().filter_map(Result::transpose).collect::<Result<_, String>>()?;
            // Plan every source edit before writing anything: a collision or parse error must not leave a partial refactor.
            let dirty_configs = guard_rustfmt(rustfmt_configs, check)?;
            if check && (!changes.is_empty() || !dirty_configs.is_empty()) {
                for f in dirty_configs { println!("would update {}", f.display()) }
                for (f, _) in changes { println!("would reformat {}", f.display()) }
                return Ok(1);
            }
            for (f, new) in changes { fs::write(f, new).map_err(in_file(f))?; }
            Ok(0)
        }
    }
}

fn main() { std::process::exit(match run() { Ok(code) => code, Err(e) => { eprintln!("{e}"); 2 } }); }
