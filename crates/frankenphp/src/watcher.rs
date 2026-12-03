//! File watching: restarts the workers when watched files change and reports
//! changed files to the hot reload callback.
//!
//! Port of upstream `internal/watcher` and `watcher.go`. Each pattern is split
//! into a base directory, watched recursively, and a glob matched against the
//! path of every filesystem event below it. Events are debounced and grouped
//! per pattern group before the callbacks run.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use notify::Watcher as _;
use parking_lot::Mutex;

use crate::error::Error;
use crate::runtime::{Config, Runtime};

/// Duration to wait before triggering a reload after a file change.
const DEBOUNCE_DURATION: Duration = Duration::from_millis(150);

const SEP: char = '/';

static ACTIVE: Mutex<Option<ActiveWatcher>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Events

/// Kind of change, ordered like e-dant/watcher `EffectType`: only the first
/// four trigger a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EffectType {
    Rename,
    Modify,
    Create,
    Destroy,
    Owner,
    Other,
}

/// Kind of path, ordered like e-dant/watcher `PathType`: symlinks and anything
/// after them never trigger a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PathType {
    Dir,
    File,
    SymLink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Event {
    path_name: String,
    /// The other path of a rename, empty otherwise.
    associated_path_name: String,
    effect_type: EffectType,
    path_type: PathType,
}

impl Event {
    /// Converts a notify event. Renames reported with both paths keep the
    /// destination as associated path.
    fn from_notify(event: &notify::Event) -> Option<Self> {
        let first = event.paths.first()?;
        let associated = event
            .paths
            .get(1)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        Some(Self {
            path_name: first.to_string_lossy().into_owned(),
            associated_path_name: associated,
            effect_type: effect_type(&event.kind),
            path_type: path_type(first, &event.kind),
        })
    }

    fn paths(&self) -> impl Iterator<Item = &str> {
        [self.path_name.as_str(), self.associated_path_name.as_str()]
            .into_iter()
            .filter(|p| !p.is_empty())
    }
}

fn effect_type(kind: &notify::EventKind) -> EffectType {
    use notify::EventKind;
    use notify::event::{MetadataKind, ModifyKind};

    match kind {
        EventKind::Create(_) => EffectType::Create,
        EventKind::Remove(_) => EffectType::Destroy,
        EventKind::Modify(ModifyKind::Name(_)) => EffectType::Rename,
        EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Ownership | MetadataKind::Permissions,
        )) => EffectType::Owner,
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => EffectType::Other,
        EventKind::Modify(_) | EventKind::Any => EffectType::Modify,
        EventKind::Access(_) | EventKind::Other => EffectType::Other,
    }
}

fn path_type(path: &Path, kind: &notify::EventKind) -> PathType {
    use notify::EventKind;
    use notify::event::{CreateKind, RemoveKind};

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let file_type = meta.file_type();
        return if file_type.is_symlink() {
            PathType::SymLink
        } else if file_type.is_dir() {
            PathType::Dir
        } else if file_type.is_file() {
            PathType::File
        } else {
            PathType::Other
        };
    }

    // The path is gone: rely on what the backend reported.
    match kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => {
            PathType::Dir
        }
        _ => PathType::File,
    }
}

fn is_valid_event_type(effect_type: EffectType) -> bool {
    effect_type <= EffectType::Destroy
}

fn is_valid_path_type(event: &Event) -> bool {
    event.path_type <= PathType::File
}

// ---------------------------------------------------------------------------
// Patterns

#[derive(Debug, Clone)]
struct Pattern {
    /// Index of the pattern group in `ActiveWatcher::groups`.
    group: usize,
    /// Before `parse()`: the pattern as configured. After: the watched directory.
    value: String,
    parsed_values: Vec<String>,
}

impl Pattern {
    fn new(group: usize, value: &str) -> Self {
        Self {
            group,
            value: value.to_owned(),
            parsed_values: Vec::new(),
        }
    }

    /// Splits the pattern into the watched directory and the glob parts
    /// separated by `**`.
    fn parse(&mut self) -> Result<(), Error> {
        let abs_pattern = fast_abs(&self.value)?;

        // Split where the directory ends and the pattern starts.
        let split_pattern: Vec<&str> = abs_pattern.split(SEP).collect();
        let mut pattern_without_dir = String::new();
        let mut dir = abs_pattern.clone();
        for (i, part) in split_pattern.iter().enumerate() {
            let is_filename = i == split_pattern.len() - 1 && part.contains('.');
            let is_glob_character = part.contains(['[', '*', '?', '{']);

            if is_filename || is_glob_character {
                pattern_without_dir = join(&split_pattern[i..]);
                dir = join(&split_pattern[..i]);
                break;
            }
        }

        self.parsed_values = pattern_without_dir
            .split("**")
            .map(|p| p.trim_matches(SEP).to_owned())
            .collect();

        self.value = format!("{SEP}{}", dir.trim_matches(SEP));

        if let Ok(canonical) = std::fs::canonicalize(&self.value) {
            self.value = canonical.to_string_lossy().into_owned();
        }

        Ok(())
    }

    fn allow_reload(&self, event: &Event) -> bool {
        if !is_valid_event_type(event.effect_type) || !is_valid_path_type(event) {
            return false;
        }

        // Some editors create temporary files and never modify the original
        // file, so the associated path of a rename counts as well.
        // See https://github.com/php/frankenphp/issues/1375
        self.is_valid_pattern(&event.path_name)
            || self.is_valid_pattern(&event.associated_path_name)
    }

    fn handle(&self, event: Event, events: &Sender<(usize, Event)>) {
        if self.allow_reload(&event) {
            let _ = events.send((self.group, event));
        }
    }

    fn is_valid_pattern(&self, file_name: &str) -> bool {
        if file_name.is_empty() {
            return false;
        }

        let Some(rest) = file_name.strip_prefix(self.value.as_str()) else {
            return false;
        };
        let file_name_without_dir = rest.strip_prefix(SEP).unwrap_or(rest);

        if self.parsed_values.len() == 1 {
            return match_curly_brace_pattern(&self.parsed_values[0], file_name_without_dir);
        }

        self.match_patterns(file_name_without_dir)
    }

    fn match_patterns(&self, file_name: &str) -> bool {
        let parts_to_match: Vec<&str> = file_name.split(SEP).collect();
        let parts_len = parts_to_match.len() as isize;
        let mut cursor: isize = 0;

        // With '**' every parsed value has to match, in order.
        for (i, pattern) in self.parsed_values.iter().enumerate() {
            let pattern_size = pattern.matches(SEP).count() as isize + 1;

            // The last pattern is matched against the end of the file name.
            if i == self.parsed_values.len() - 1 {
                cursor = parts_len - pattern_size;

                if cursor < 0 {
                    return false;
                }
            }

            let mut j = cursor;
            while j < parts_len {
                if j + pattern_size > parts_len {
                    return false;
                }

                cursor = j;
                let sub_pattern = parts_to_match[j as usize..(j + pattern_size) as usize].join("/");

                if match_curly_brace_pattern(pattern, &sub_pattern) {
                    cursor = j + pattern_size - 1;
                    break;
                }

                if cursor > parts_len - pattern_size - 1 {
                    return false;
                }

                j += 1;
            }
        }

        true
    }
}

/// Matches `/path/*.{php,twig,yaml}` style patterns.
fn match_curly_brace_pattern(pattern: &str, file_name: &str) -> bool {
    expand_curly_braces(pattern)
        .iter()
        .any(|sub_pattern| match_pattern(sub_pattern, file_name))
}

/// `{dir1,dir2}/path` -> `["dir1/path", "dir2/path"]`
fn expand_curly_braces(s: &str) -> Vec<String> {
    let Some((before, rest)) = s.split_once('{') else {
        return vec![s.to_owned()];
    };
    let Some((inside, after)) = rest.split_once('}') else {
        return vec![s.to_owned()];
    };

    inside
        .split(',')
        .flat_map(|sub_pattern| expand_curly_braces(&format!("{before}{sub_pattern}{after}")))
        .collect()
}

fn match_pattern(pattern: &str, file_name: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }

    match glob_match(pattern.as_bytes(), file_name.as_bytes()) {
        Ok(matches) => matches,
        Err(BadPattern) => {
            tracing::error!(
                file = file_name,
                pattern,
                "failed to match filename: syntax error in pattern"
            );
            false
        }
    }
}

/// Checks the glob syntax of a pattern the way `filepath.Match` would report
/// `ErrBadPattern` while matching.
fn check_pattern_syntax(pattern: &Pattern) -> Result<(), BadPattern> {
    for parsed in &pattern.parsed_values {
        for alternative in expand_curly_braces(parsed) {
            let mut rest = alternative.as_bytes();
            while !rest.is_empty() {
                let (_, chunk, next) = scan_chunk(rest);
                match_chunk(chunk, b"")?;
                rest = next;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Port of Go's path/filepath Match, Clean and Join (Unix flavour).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BadPattern;

const RUNE_ERROR: u32 = 0xFFFD;

/// Decodes the first UTF-8 rune like `utf8.DecodeRuneInString`.
fn decode_rune(s: &[u8]) -> (u32, usize) {
    let width = match s.first() {
        None => return (RUNE_ERROR, 0),
        Some(b) if *b < 0x80 => return (u32::from(*b), 1),
        Some(b) if b & 0xE0 == 0xC0 => 2,
        Some(b) if b & 0xF0 == 0xE0 => 3,
        Some(b) if b & 0xF8 == 0xF0 => 4,
        Some(_) => return (RUNE_ERROR, 1),
    };
    match s.get(..width).map(std::str::from_utf8) {
        Some(Ok(decoded)) => (decoded.chars().next().map_or(RUNE_ERROR, u32::from), width),
        _ => (RUNE_ERROR, 1),
    }
}

fn glob_match(mut pattern: &[u8], mut name: &[u8]) -> Result<bool, BadPattern> {
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            // A trailing * matches the rest of the name unless it has a separator.
            return Ok(!name.contains(&b'/'));
        }

        // Look for a match at the current position. The last chunk has to
        // exhaust the name, otherwise the star may still match.
        let result = match_chunk(chunk, name);
        if let Ok(Some(t)) = result {
            if t.is_empty() || !pattern.is_empty() {
                name = t;
                continue;
            }
        }
        result?;

        if star {
            // Look for a match skipping i+1 bytes; a star cannot skip a separator.
            let mut i = 0;
            while i < name.len() && name[i] != b'/' {
                if let Some(t) = match_chunk(chunk, &name[i + 1..])? {
                    if pattern.is_empty() && !t.is_empty() {
                        i += 1;
                        continue;
                    }
                    name = t;
                    continue 'pattern;
                }
                i += 1;
            }
        }

        return Ok(false);
    }

    Ok(name.is_empty())
}

/// Returns the next non-star segment of the pattern, possibly preceded by a star.
fn scan_chunk(mut pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let mut star = false;
    while let Some(b'*') = pattern.first() {
        pattern = &pattern[1..];
        star = true;
    }

    let mut in_range = false;
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'\\' => {
                // Error check handled in match_chunk: bad pattern.
                if i + 1 < pattern.len() {
                    i += 1;
                }
            }
            b'[' => in_range = true,
            b']' => in_range = false,
            b'*' if !in_range => return (star, &pattern[..i], &pattern[i..]),
            _ => {}
        }
        i += 1;
    }

    (star, pattern, &[])
}

/// Checks whether the chunk matches the beginning of `s` and returns the rest.
/// After a mismatch the chunk is still processed to report syntax errors.
fn match_chunk<'a>(mut chunk: &[u8], mut s: &'a [u8]) -> Result<Option<&'a [u8]>, BadPattern> {
    let mut failed = false;
    while !chunk.is_empty() {
        failed = failed || s.is_empty();
        match chunk[0] {
            b'[' => {
                let mut r = 0;
                if !failed {
                    let (decoded, n) = decode_rune(s);
                    r = decoded;
                    s = &s[n..];
                }
                chunk = &chunk[1..];
                let mut negated = false;
                if let Some(b'^') = chunk.first() {
                    negated = true;
                    chunk = &chunk[1..];
                }

                let mut matched = false;
                let mut nrange = 0;
                loop {
                    if chunk.first() == Some(&b']') && nrange > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = get_esc(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk[0] == b'-' {
                        let (h, rest) = get_esc(&chunk[1..])?;
                        hi = h;
                        chunk = rest;
                    }
                    matched = matched || (lo <= r && r <= hi);
                    nrange += 1;
                }
                failed = failed || matched == negated;
            }
            b'?' => {
                if !failed {
                    failed = s[0] == b'/';
                    let (_, n) = decode_rune(s);
                    s = &s[n..];
                }
                chunk = &chunk[1..];
            }
            c => {
                let mut c = c;
                if c == b'\\' {
                    chunk = &chunk[1..];
                    match chunk.first() {
                        Some(escaped) => c = *escaped,
                        None => return Err(BadPattern),
                    }
                }
                if !failed {
                    failed = c != s[0];
                    s = &s[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }

    if failed { Ok(None) } else { Ok(Some(s)) }
}

/// Gets a possibly escaped character of a character class.
fn get_esc(mut chunk: &[u8]) -> Result<(u32, &[u8]), BadPattern> {
    if chunk.is_empty() || chunk[0] == b'-' || chunk[0] == b']' {
        return Err(BadPattern);
    }
    if chunk[0] == b'\\' {
        chunk = &chunk[1..];
        if chunk.is_empty() {
            return Err(BadPattern);
        }
    }
    let (r, n) = decode_rune(chunk);
    let rest = &chunk[n..];
    if (r == RUNE_ERROR && n == 1) || rest.is_empty() {
        return Err(BadPattern);
    }
    Ok((r, rest))
}

/// Lexical path cleaning like Go's `filepath.Clean`.
fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }

    let rooted = path.starts_with(SEP);
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(SEP) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            _ => parts.push(part),
        }
    }

    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// Joins the non-empty elements and cleans the result, like `filepath.Join`.
fn join(elements: &[&str]) -> String {
    let non_empty: Vec<&str> = elements.iter().copied().filter(|e| !e.is_empty()).collect();
    if non_empty.is_empty() {
        return String::new();
    }
    clean(&non_empty.join("/"))
}

/// Absolute, cleaned path relative to the canonical working directory, like
/// upstream `fastabs.FastAbs`.
fn fast_abs(path: &str) -> Result<String, Error> {
    if path.starts_with(SEP) {
        return Ok(clean(path));
    }

    let wd = std::env::current_dir()
        .map_err(|e| Error::Config(format!("cannot resolve watch pattern {path:?}: {e}")))?;
    let wd = std::fs::canonicalize(&wd).unwrap_or(wd);

    Ok(join(&[&wd.to_string_lossy(), path]))
}

// ---------------------------------------------------------------------------
// Watching

type OnChange = Arc<dyn Fn(&[PathBuf]) + Send + Sync>;

enum GroupKind {
    /// Patterns of a worker: a change restarts the workers.
    Worker,
    HotReload(OnChange),
}

struct PatternGroup {
    patterns: Vec<String>,
    kind: GroupKind,
}

struct ActiveWatcher {
    watchers: Vec<notify::RecommendedWatcher>,
    stop: Sender<()>,
    listener: JoinHandle<()>,
}

fn pattern_groups(config: &Config) -> Vec<PatternGroup> {
    let mut groups: Vec<PatternGroup> = config
        .workers
        .iter()
        .filter(|w| !w.watch.is_empty())
        .map(|w| PatternGroup {
            patterns: w.watch.clone(),
            kind: GroupKind::Worker,
        })
        .collect();

    for hot_reload in &config.hot_reload {
        groups.push(PatternGroup {
            patterns: hot_reload.patterns.clone(),
            kind: GroupKind::HotReload(hot_reload.on_change.clone()),
        });
    }

    groups
}

fn parse_patterns(groups: &[PatternGroup]) -> Result<Vec<Pattern>, Error> {
    let mut patterns = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        for value in &group.patterns {
            let mut pattern = Pattern::new(index, value);
            pattern.parse()?;
            check_pattern_syntax(&pattern).map_err(|BadPattern| {
                Error::Config(format!(
                    "invalid watch pattern {value:?}: syntax error in pattern"
                ))
            })?;
            patterns.push(pattern);
        }
    }
    Ok(patterns)
}

pub(crate) fn validate(config: &Config) -> Result<(), Error> {
    parse_patterns(&pattern_groups(config)).map(|_| ())
}

pub(crate) fn start(rt: &Arc<Runtime>, config: &Config) -> Result<(), Error> {
    let watching = config.workers.iter().any(|w| !w.watch.is_empty());
    rt.set_watcher_enabled(watching);

    let groups = pattern_groups(config);
    if groups.is_empty() {
        return Ok(());
    }

    // A previous runtime that was not stopped must not keep watching.
    stop();

    let patterns = parse_patterns(&groups)?;
    let (events_tx, events_rx) = crossbeam_channel::unbounded();
    let (stop_tx, stop_rx) = crossbeam_channel::bounded(0);

    let mut watchers = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        tracing::debug!(pattern = %pattern.value, "watching");
        let dir = PathBuf::from(&pattern.value);
        let tx = events_tx.clone();
        let created =
            notify::recommended_watcher(
                move |result: notify::Result<notify::Event>| match result {
                    Ok(event) => {
                        if let Some(event) = Event::from_notify(&event) {
                            pattern.handle(event, &tx);
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "file watcher error"),
                },
            );

        let mut watcher = match created {
            Ok(watcher) => watcher,
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "cannot create the file watcher");
                continue;
            }
        };
        if let Err(e) = watcher.watch(&dir, notify::RecursiveMode::Recursive) {
            tracing::warn!(dir = %dir.display(), error = %e, "giving up watching");
            continue;
        }
        watchers.push(watcher);
    }
    drop(events_tx);

    let listener = std::thread::Builder::new()
        .name("frankenphp-watcher".into())
        .spawn(move || listen_for_file_events(groups, events_rx, stop_rx))
        .map_err(|e| Error::Config(format!("cannot start the file watcher: {e}")))?;

    *ACTIVE.lock() = Some(ActiveWatcher {
        watchers,
        stop: stop_tx,
        listener,
    });

    Ok(())
}

pub(crate) fn stop() {
    let Some(active) = ACTIVE.lock().take() else {
        return;
    };

    tracing::debug!("stopping watcher");

    drop(active.watchers);
    drop(active.stop);
    // A callback running on the listener may itself shut the runtime down.
    if active.listener.thread().id() != std::thread::current().id() {
        let _ = active.listener.join();
    }
}

fn listen_for_file_events(
    groups: Vec<PatternGroup>,
    events: Receiver<(usize, Event)>,
    stop: Receiver<()>,
) {
    let mut deadline: Option<Instant> = None;
    let mut events_per_group: Vec<Vec<Event>> = groups.iter().map(|_| Vec::new()).collect();

    loop {
        let timer = match deadline {
            Some(at) => crossbeam_channel::at(at),
            None => crossbeam_channel::never(),
        };

        crossbeam_channel::select! {
            recv(stop) -> _ => return,
            recv(events) -> message => match message {
                Ok((group, event)) => {
                    deadline = Some(Instant::now() + DEBOUNCE_DURATION);
                    events_per_group[group].push(event);
                }
                // Every pattern failed to watch: wait for stop().
                Err(_) => {
                    let _ = stop.recv();
                    return;
                }
            },
            recv(timer) -> _ => {
                deadline = None;
                tracing::info!(
                    events = ?events_per_group.iter().flatten().collect::<Vec<_>>(),
                    "filesystem changes detected"
                );
                schedule_reload(&groups, &events_per_group);
                events_per_group.iter_mut().for_each(Vec::clear);
            }
        }
    }
}

/// Runs the callbacks in group order: worker groups first, then hot reload.
fn schedule_reload(groups: &[PatternGroup], events_per_group: &[Vec<Event>]) {
    let restart_workers = groups
        .iter()
        .zip(events_per_group)
        .any(|(g, e)| matches!(g.kind, GroupKind::Worker) && !e.is_empty());
    if restart_workers {
        crate::runtime::schedule_restart();
    }

    for (group, events) in groups.iter().zip(events_per_group) {
        let GroupKind::HotReload(on_change) = &group.kind else {
            continue;
        };
        // Upstream also calls a group without patterns, with no events.
        if !group.patterns.is_empty() && events.is_empty() {
            continue;
        }

        let mut changed: Vec<PathBuf> = Vec::new();
        for path in events.iter().flat_map(Event::paths) {
            let path = PathBuf::from(path);
            if !changed.contains(&path) {
                changed.push(path);
            }
        }
        on_change(&changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(path_name: &str) -> Event {
        // Zero values of the upstream event: a rename of a directory.
        Event {
            path_name: path_name.to_owned(),
            associated_path_name: String::new(),
            effect_type: EffectType::Rename,
            path_type: PathType::Dir,
        }
    }

    fn new_pattern(value: &str) -> Pattern {
        let mut p = Pattern::new(0, value);
        p.parse().expect("pattern parses");
        p
    }

    fn relative_dir(relative_path: &str) -> String {
        let wd = std::env::current_dir().unwrap();
        let wd = std::fs::canonicalize(&wd).unwrap_or(wd);
        join(&[&wd.to_string_lossy(), &format!("./{relative_path}")])
    }

    fn has_dir(p: &str, dir: &str) {
        assert_eq!(new_pattern(p).value, dir, "pattern {p:?}");
    }

    fn assert_pattern_match(p: &str, file_name: &str) {
        assert!(
            new_pattern(p).allow_reload(&event(file_name)),
            "pattern {p:?} should match {file_name:?}"
        );
    }

    fn assert_pattern_not_match(p: &str, file_name: &str) {
        assert!(
            !new_pattern(p).allow_reload(&event(file_name)),
            "pattern {p:?} should not match {file_name:?}"
        );
    }

    #[test]
    fn disallow_on_event_type_bigger_than_3() {
        let w = new_pattern("/some/path");
        let mut e = event("/some/path/watch-me.php");
        e.effect_type = EffectType::Owner;
        assert!(!w.allow_reload(&e));
    }

    #[test]
    fn disallow_on_path_type_bigger_than_2() {
        let w = new_pattern("/some/path");
        let mut e = event("/some/path/watch-me.php");
        e.path_type = PathType::SymLink;
        assert!(!w.allow_reload(&e));
    }

    #[test]
    fn watches_correct_dir() {
        let data = [
            ("/path", "/path".to_owned()),
            ("/path/", "/path".to_owned()),
            ("/path/**/*.php", "/path".to_owned()),
            ("/path/*.php", "/path".to_owned()),
            ("/path/*/*.php", "/path".to_owned()),
            ("/path/?path/*.php", "/path".to_owned()),
            ("/path/{dir1,dir2}/**/*.php", "/path".to_owned()),
            (".", relative_dir("")),
            ("./", relative_dir("")),
            ("./**", relative_dir("")),
            ("..", relative_dir("/..")),
        ];
        for (pattern, dir) in data {
            has_dir(pattern, &dir);
        }
    }

    #[test]
    fn valid_recursive_directories() {
        let data = [
            ("/path", "/path/file.php".to_owned()),
            ("/path", "/path/subpath/file.php".to_owned()),
            ("/path/", "/path/subpath/file.php".to_owned()),
            ("/path**", "/path/subpath/file.php".to_owned()),
            ("/path/**", "/path/subpath/file.php".to_owned()),
            ("/path/**/", "/path/subpath/file.php".to_owned()),
            (".", relative_dir("file.php")),
            (".", relative_dir("subpath/file.php")),
            ("./**", relative_dir("subpath/file.php")),
            ("..", relative_dir("subpath/file.php")),
        ];
        for (pattern, file) in data {
            assert_pattern_match(pattern, &file);
        }
    }

    #[test]
    fn invalid_recursive_directories() {
        let data = [
            ("/path", "/other/file.php"),
            ("/path/**", "/other/file.php"),
            (".", "/other/file.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_not_match(pattern, file);
        }
    }

    #[test]
    fn valid_non_recursive_file_patterns() {
        let data = [
            ("/*.php", "/file.php".to_owned()),
            ("/path/*.php", "/path/file.php".to_owned()),
            ("/path/?ile.php", "/path/file.php".to_owned()),
            ("/path/file.php", "/path/file.php".to_owned()),
            ("*.php", relative_dir("file.php")),
            ("./*.php", relative_dir("file.php")),
        ];
        for (pattern, file) in data {
            assert_pattern_match(pattern, &file);
        }
    }

    #[test]
    fn invalid_non_recursive_file_patterns() {
        let data = [
            ("/path/*.txt", "/path/file.php".to_owned()),
            ("/path/*.php", "/path/subpath/file.php".to_owned()),
            ("/*.php", "/path/file.php".to_owned()),
            ("*.txt", relative_dir("file.php")),
            ("*.php", relative_dir("subpath/file.php")),
        ];
        for (pattern, file) in data {
            assert_pattern_not_match(pattern, &file);
        }
    }

    #[test]
    fn valid_recursive_file_patterns() {
        let data = [
            ("/path/**/*.php", "/path/file.php".to_owned()),
            ("/path/**/*.php", "/path/subpath/file.php".to_owned()),
            ("/path/**/?ile.php", "/path/subpath/file.php".to_owned()),
            ("/path/**/file.php", "/path/subpath/file.php".to_owned()),
            ("**/*.php", relative_dir("file.php")),
            ("**/*.php", relative_dir("subpath/file.php")),
            ("./**/*.php", relative_dir("subpath/file.php")),
        ];
        for (pattern, file) in data {
            assert_pattern_match(pattern, &file);
        }
    }

    #[test]
    fn invalid_recursive_file_patterns() {
        let data = [
            ("/path/**/*.txt", "/path/file.php"),
            ("/path/**/*.txt", "/other/file.php"),
            ("/path/**/*.txt", "/path/subpath/file.php"),
            ("/path/**/?ilm.php", "/path/subpath/file.php"),
            ("**/*.php", "/other/file.php"),
            (".**/*.php", "/other/file.php"),
            ("./**/*.php", "/other/file.php"),
            ("/a/**/very/long/path.php", "/a/short.php"),
            ("", ""),
            ("/a/**/b/c/d/**/e.php", "/a/x/e.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_not_match(pattern, file);
        }
    }

    #[test]
    fn valid_directory_patterns() {
        let data = [
            ("/path/*/*.php", "/path/subpath/file.php"),
            ("/path/*/*/*.php", "/path/subpath/subpath/file.php"),
            ("/path/?/*.php", "/path/1/file.php"),
            ("/path/**/vendor/*.php", "/path/vendor/file.php"),
            ("/path/**/vendor/*.php", "/path/subpath/vendor/file.php"),
            ("/path/**/vendor/**/*.php", "/path/vendor/file.php"),
            (
                "/path/**/vendor/**/*.php",
                "/path/subpath/subpath/vendor/subpath/subpath/file.php",
            ),
            (
                "/path/**/vendor/*/*.php",
                "/path/subpath/subpath/vendor/subpath/file.php",
            ),
            ("/path*/path*/*", "/path1/path2/file.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_match(pattern, file);
        }
    }

    #[test]
    fn invalid_directory_patterns() {
        let data = [
            ("/path/subpath/*.php", "/path/other/file.php"),
            ("/path/*/*.php", "/path/subpath/subpath/file.php"),
            ("/path/?/*.php", "/path/subpath/file.php"),
            ("/path/*/*/*.php", "/path/subpath/file.php"),
            ("/path/*/*/*.php", "/path/subpath/subpath/subpath/file.php"),
            (
                "/path/**/vendor/*.php",
                "/path/subpath/vendor/subpath/file.php",
            ),
            ("/path/**/vendor/*.php", "/path/subpath/file.php"),
            ("/path/**/vendor/**/*.php", "/path/subpath/file.php"),
            (
                "/path/**/vendor/**/*.txt",
                "/path/subpath/vendor/subpath/file.php",
            ),
            (
                "/path/**/vendor/**/*.php",
                "/path/subpath/subpath/subpath/file.php",
            ),
            (
                "/path/**/vendor/*/*.php",
                "/path/subpath/vendor/subpath/subpath/file.php",
            ),
            ("/path*/path*", "/path1/path1/file.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_not_match(pattern, file);
        }
    }

    #[test]
    fn valid_curly_brace_patterns() {
        let data = [
            ("/path/*.{php}", "/path/file.php"),
            ("/path/*.{php,twig}", "/path/file.php"),
            ("/path/*.{php,twig}", "/path/file.twig"),
            ("/path/**/{file.php,file.twig}", "/path/subpath/file.twig"),
            ("/path/{dir1,dir2}/file.php", "/path/dir1/file.php"),
            ("/path/{dir1,dir2}/file.php", "/path/dir2/file.php"),
            (
                "/app/{app,config,resources}/**/*.php",
                "/app/app/subpath/file.php",
            ),
            (
                "/app/{app,config,resources}/**/*.php",
                "/app/config/subpath/file.php",
            ),
            ("/path/{dir1,dir2}/{a,b}{a,b}.php", "/path/dir1/ab.php"),
            ("/path/{dir1,dir2}/{a,b}{a,b}.php", "/path/dir2/aa.php"),
            ("/path/{dir1,dir2}/{a,b}{a,b}.php", "/path/dir2/bb.php"),
            ("/path/{dir1/test.php,dir2/test.php}", "/path/dir1/test.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_match(pattern, file);
        }
    }

    #[test]
    fn invalid_curly_brace_patterns() {
        let data = [
            ("/path/*.{php}", "/path/file.txt"),
            ("/path/*.{php,twig}", "/path/file.txt"),
            ("/path/{file.php,file.twig}", "/path/file.txt"),
            ("/path/{dir1,dir2}/file.php", "/path/dir3/file.php"),
            ("/path/{dir1,dir2}/**/*.php", "/path/dir1/subpath/file.txt"),
            ("/path/{dir1,dir2}/{a,b}{a,b}.php", "/path/dir1/ac.php"),
            ("/path/{}/{a,b}{a,b}.php", "/path/dir1/ac.php"),
            ("/path/}dir{/{a,b}{a,b}.php", "/path/dir1/aa.php"),
        ];
        for (pattern, file) in data {
            assert_pattern_not_match(pattern, file);
        }
    }

    #[test]
    fn an_associated_event_triggers_the_watcher() {
        let w = new_pattern("/**/*.php");
        let (tx, rx) = crossbeam_channel::unbounded();

        let mut e = event("/path/temporary_file");
        e.associated_path_name = "/path/file.php".to_owned();
        w.handle(e.clone(), &tx);

        assert_eq!(rx.try_recv().expect("event forwarded").1, e);
    }

    // Checks beyond upstream pattern_test.go.

    #[test]
    fn go_match_semantics() {
        assert_eq!(glob_match(b"[a-c]x", b"bx"), Ok(true));
        assert_eq!(glob_match(b"[^a-c]x", b"bx"), Ok(false));
        assert_eq!(glob_match(b"a\\*b", b"a*b"), Ok(true));
        assert_eq!(glob_match(b"*", b"a/b"), Ok(false));
        assert_eq!(glob_match(b"a*b*c", b"axxbyyc"), Ok(true));
        assert_eq!(glob_match(b"[", b"a"), Err(BadPattern));
        assert_eq!(glob_match(b"a\\", b"a"), Err(BadPattern));
        assert!(!match_pattern("[", "a"));
    }

    #[test]
    fn rejects_invalid_syntax() {
        let config = Config {
            hot_reload: vec![crate::runtime::HotReload {
                patterns: vec!["/path/[a-".into()],
                on_change: Arc::new(|_| {}),
            }],
            ..Default::default()
        };
        assert!(matches!(validate(&config), Err(Error::Config(_))));

        let config = Config {
            hot_reload: vec![crate::runtime::HotReload {
                patterns: vec!["/path/**/*.{php,twig}".into()],
                on_change: Arc::new(|_| {}),
            }],
            ..Default::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn clean_like_go() {
        assert_eq!(clean("/a/b/../c/./d/"), "/a/c/d");
        assert_eq!(clean("/../a"), "/a");
        assert_eq!(clean("a/../.."), "..");
        assert_eq!(join(&["", "path"]), "path");
        assert_eq!(join(&[""]), "");
    }

    #[test]
    fn hot_reload_receives_changed_files() {
        let dir = std::env::temp_dir().join(format!("frankenphp-watcher-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();

        let (tx, rx) = crossbeam_channel::unbounded::<Vec<PathBuf>>();
        let groups = vec![PatternGroup {
            patterns: vec![format!("{}/**/*.txt", dir.display())],
            kind: GroupKind::HotReload(Arc::new(move |paths: &[PathBuf]| {
                let _ = tx.send(paths.to_vec());
            })),
        }];
        let patterns = parse_patterns(&groups).unwrap();
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(0);
        let listener =
            std::thread::spawn(move || listen_for_file_events(groups, events_rx, stop_rx));

        let mut watcher = {
            let pattern = patterns[0].clone();
            let events_tx = events_tx.clone();
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                if let Some(event) = result.ok().as_ref().and_then(Event::from_notify) {
                    pattern.handle(event, &events_tx);
                }
            })
            .unwrap()
        };
        watcher
            .watch(&dir, notify::RecursiveMode::Recursive)
            .unwrap();

        // Ignored file first: only the matching one may be reported.
        std::fs::write(dir.join("ignored.php"), "x").unwrap();
        let changed = dir.join("changed.txt");
        let mut received = None;
        for _ in 0..40 {
            std::fs::write(&changed, "x").unwrap();
            if let Ok(paths) = rx.recv_timeout(Duration::from_millis(250)) {
                received = Some(paths);
                break;
            }
        }

        drop(watcher);
        drop(stop_tx);
        listener.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(received.expect("hot reload callback called"), vec![changed]);
    }
}
