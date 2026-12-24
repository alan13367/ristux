//! `git archive`: the files of a commit as one `tar` or `zip` file.

use std::{
    io::{self, Write},
    path::Path,
};

use gix::{
    ObjectId,
    attrs::StateRef,
    bstr::{BStr, BString, ByteSlice},
    objs::Kind,
};

use crate::{
    changes::Filter,
    index::Index,
    pretty::Pretty,
    repository::Git,
    stop::{About, Result, fatal},
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git archive [<options>] <tree-ish> [<path>...]
   or: git archive --list
   or: git archive --remote <repo> [--exec <cmd>] [<options>] <tree-ish> [<path>...]
   or: git archive --remote <repo> [--exec <cmd>] --list

    --[no-]format <fmt>   archive format
    --[no-]prefix <prefix>
                          prepend prefix to each pathname in the archive
    --[no-]add-file <file>
                          add untracked file to archive
    --[no-]add-virtual-file <path:content>
                          add untracked file to archive
    -o, --[no-]output <file>
                          write the archive to this file
    --[no-]worktree-attributes
                          read .gitattributes in working directory
    -v, --[no-]verbose    report archived files on stderr
    --mtime <time>        set modification time of archive entries
    -NUM                  set compression level

    -l, --[no-]list       list supported archive formats

    --[no-]remote <repo>  retrieve the archive from remote repository <repo>
    --[no-]exec <command> path to the remote git-upload-archive command
",
    options: "/format= /prefix= /add-file= /add-virtual-file= o/output= /worktree-attributes \
              v/verbose /!mtime= # l/list /remote= /exec=",
    style: Style::Usual,
};

/// Something to put into the archive.
struct Item {
    path: BString,
    mode: u32,
    id: ObjectId,
    data: Vec<u8>,
}

pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    if words.has("list") {
        print!("tar\ntgz\ntar.gz\nzip\n");
        return Ok(());
    }
    if words.has("remote") {
        return fatal("--remote is not supported");
    }
    let Some((word, paths)) = words.operands.split_first() else {
        return Err(KNOWN.wrong(""));
    };
    let output = words.value("output").filter(|name| *name != "-");
    let by_name = output.and_then(|name| {
        let endings = [
            ("tar.gz", ".tar.gz"),
            ("tgz", ".tgz"),
            ("zip", ".zip"),
            ("tar", ".tar"),
        ];
        let found = endings.iter().find(|(_, end)| name.ends_with(end));
        found.map(|(format, _)| *format)
    });
    let format = words.value("format").or(by_name).unwrap_or("tar");
    if !["tar", "tgz", "tar.gz", "zip"].contains(&format) {
        return fatal(format!("Unknown archive format '{format}'"));
    }
    let level = words.value("#").and_then(|level| level.parse::<u32>().ok());
    if let Some(level) = level.filter(|_| format == "tar") {
        return fatal(format!("Argument not supported for format 'tar': -{level}"));
    }
    let git = Git::open()?;
    let Some(object) = git.find(word) else {
        return fatal(format!("not a valid object name: {word}"));
    };
    let is_commit = git.kind(git.peel(object)?)? == Kind::Commit;
    let commit = is_commit.then(|| git.peel(object)).transpose()?;
    let mut tree = git
        .tree_of(object)
        .or_else(|_| fatal(format!("not a tree object: {object}")))?;
    let time = match (words.value("mtime"), commit) {
        (Some(text), _) => crate::repository::time(text),
        (None, Some(commit)) => git.read_commit(commit)?.committer.time,
        (None, None) => crate::moves::now().0,
    };
    // Only what is below the current directory.
    if !git.prefix.is_empty() {
        let name = git.prefix.to_str_lossy();
        let inner = git
            .repo
            .find_tree(tree)?
            .lookup_entry_by_path(name.trim_end_matches('/'))?;
        match inner.filter(|entry| entry.mode().is_tree()) {
            Some(entry) => tree = entry.object_id(),
            None => return fatal("current working directory is untracked"),
        }
    }
    let items = read(&git, &words, tree, commit, paths)?;
    let umask = match git.setting("tar.umask").as_deref() {
        // Safety: this only reads and changes the mask of the own process.
        Some("user") => unsafe {
            let old = libc::umask(0o022);
            libc::umask(old);
            u32::from(old)
        },
        Some(text) => u32::from_str_radix(text, 8).unwrap_or(0o002),
        None => 0o002,
    };
    let mut data: Vec<u8> = Vec::new();
    match format {
        "zip" => zip(&items, commit, time, level, &mut data)?,
        "tar" => tar(&items, commit, time, umask, &mut data)?,
        _ => {
            let level = level.map_or(flate2::Compression::default(), flate2::Compression::new);
            let mut packer = flate2::GzBuilder::new()
                .operating_system(3)
                .write(data, level);
            tar(&items, commit, time, umask, &mut packer)?;
            data = packer.finish()?;
        }
    }
    match output {
        Some(name) => {
            std::fs::write(name, data).about(format!("could not open '{name}' for writing"))
        }
        None => Ok(io::stdout().write_all(&data)?),
    }
}

fn read(
    git: &Git,
    words: &Words,
    tree: ObjectId,
    commit: Option<ObjectId>,
    paths: &[String],
) -> Result<Vec<Item>> {
    use gix::worktree::stack::state::attributes::Source;
    let prefix = words.value("prefix").unwrap_or_default();
    let mut items: Vec<Item> = Vec::new();
    let say = |path: &BStr| {
        if words.has("verbose") {
            eprintln!("{path}");
        }
    };
    let directory = |path: BString, id: ObjectId| Item {
        path,
        mode: 0o040777,
        id,
        data: Vec::new(),
    };
    if prefix.ends_with('/') {
        let name = format!("{}/", prefix.trim_end_matches('/'));
        say(name.as_str().into());
        items.push(directory(name.into(), tree));
    }
    // Here patterns start from the tree, and each one must fit something.
    let files = Index::of_tree(git, Some(tree))?;
    let patterns: Vec<BString> = git.patterns(paths)?;
    let whole = |path: &BString| BString::from([&git.prefix[..], path].concat());
    for (word, pattern) in paths.iter().zip(&patterns) {
        let mut filter = Filter::new(git, std::slice::from_ref(pattern))?;
        if !files
            .files
            .keys()
            .any(|path| filter.includes(whole(path).as_bstr()))
        {
            return fatal(format!("pathspec '{word}' did not match any files"));
        }
    }
    let mut filter = Filter::new(git, &patterns)?;
    let source = match words.has("worktree-attributes") {
        true => Source::WorktreeThenIdMapping,
        false => Source::IdMapping,
    };
    let index = git.repo.index_from_tree(&tree)?;
    let mut stack = git.repo.attributes_only(&index, source)?;
    let mut has = |path: &BStr, is_dir: bool, name: &str| -> Result<bool> {
        let mut found = stack.selected_attribute_matches([name]);
        let mode = match is_dir {
            true => gix::index::entry::Mode::DIR,
            false => gix::index::entry::Mode::FILE,
        };
        stack
            .at_entry(path, Some(mode))?
            .matching_attributes(&mut found);
        let is_set = |state: StateRef<'_>| matches!(state, StateRef::Set);
        Ok(found
            .iter_selected()
            .any(|one| is_set(one.assignment.state)))
    };
    let (mut pipeline, _) = git.repo.filter_pipeline(Some(tree))?;
    // The directories above the last file, and whether each one is left out.
    let mut above: Vec<(BString, bool)> = Vec::new();
    for (path, entries) in &files.files {
        let Some(entry) = entries
            .first()
            .filter(|_| filter.includes(whole(path).as_bstr()))
        else {
            continue;
        };
        above.retain(|(dir, _)| path.starts_with(dir));
        let start = above.last().map_or(0, |(dir, _)| dir.len());
        let mut new = Vec::new();
        for at in path[start..].find_iter(b"/") {
            let dir = path[..start + at + 1].as_bstr();
            let is_out = above.last().is_some_and(|(_, is_out)| *is_out)
                || has(path[..start + at].as_bstr(), true, "export-ignore")?;
            above.push((dir.to_owned(), is_out));
            new.push(dir.to_owned());
        }
        if above.last().is_some_and(|(_, is_out)| *is_out) {
            continue;
        }
        for dir in new {
            let id = git
                .repo
                .find_tree(tree)?
                .lookup_entry_by_path(dir.trim_end_with(|c| c == '/').to_str_lossy().as_ref())?;
            let name = BString::from([prefix.as_bytes(), &dir].concat());
            say(name.as_bstr());
            items.push(directory(name, id.map_or(tree, |entry| entry.object_id())));
        }
        if has(path.as_bstr(), false, "export-ignore")? {
            continue;
        }
        let mut name = BString::from([prefix.as_bytes(), path].concat());
        let data = match entry.mode {
            0o160000 => {
                name.push(b'/');
                Vec::new()
            }
            0o120000 => git.repo.find_object(entry.id)?.detach().data,
            _ => {
                use io::Read;
                let content = git.repo.find_object(entry.id)?.detach().data;
                let mut data = Vec::new();
                pipeline
                    .convert_to_worktree(&content, path.as_bstr(), Default::default())?
                    .read_to_end(&mut data)?;
                match commit {
                    Some(commit) if has(path.as_bstr(), false, "export-subst")? => {
                        fill(git, commit, &data)?
                    }
                    _ => data,
                }
            }
        };
        say(name.as_bstr());
        items.push(Item {
            path: name,
            mode: entry.mode,
            id: entry.id,
            data,
        });
    }
    // The order of these options matters, because each file goes below the prefix before it.
    let mut prefix = "";
    for given in &words.options {
        let value = given.value.as_deref().unwrap_or_default();
        let (path, mode, data) = match given.name {
            "prefix" => {
                prefix = value;
                continue;
            }
            "add-file" => {
                let Ok(facts) = std::fs::metadata(value) else {
                    return fatal(format!("File not found: {value}"));
                };
                let name = Path::new(value)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let mode = match git.is_program(Path::new(value)) {
                    true => 0o100755,
                    false => 0o100644,
                };
                if !facts.is_file() {
                    return fatal(format!("Not a regular file: {value}"));
                }
                (format!("{prefix}{name}"), mode, std::fs::read(value)?)
            }
            "add-virtual-file" => {
                let Some((name, content)) = value.split_once(':') else {
                    return fatal(format!("missing colon: '{value}'"));
                };
                (name.to_owned(), 0o100644, content.as_bytes().to_vec())
            }
            _ => continue,
        };
        say(path.as_str().into());
        items.push(Item {
            path: path.into(),
            mode,
            id: git.repo.object_hash().null(),
            data,
        });
    }
    Ok(items)
}

/// Puts facts about the commit in the place of `$Format:...$`.
fn fill(git: &Git, commit: ObjectId, data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = data;
    while let Some(start) = rest.find(b"$Format:") {
        let inner = &rest[start + 8..];
        let Some(len) = inner.find_byte(b'$') else {
            break;
        };
        out.extend_from_slice(&rest[..start]);
        let mut pretty = Pretty::plain(git);
        pretty.choose(&format!("format:{}", inner[..len].to_str_lossy()))?;
        pretty.decorations = Some(crate::revisions::Decorations::read(git)?);
        let reached = crate::revisions::Reached {
            id: commit,
            parents: Vec::new(),
            time: 0,
        };
        pretty.write(&reached, "", None, None, &mut out)?;
        rest = &inner[len + 1..];
    }
    out.extend_from_slice(rest);
    Ok(out)
}

const BLOCK: usize = 512;

/// A line for facts that do not fit in the head of a file. It starts with its own length.
fn extended(key: &str, value: &[u8]) -> Vec<u8> {
    let rest = key.len() + value.len() + 3;
    let mut len = rest + 1;
    while len != rest + len.to_string().len() {
        len = rest + len.to_string().len();
    }
    [format!("{len} {key}=").as_bytes(), value, b"\n"].concat()
}

fn head(name: &[u8], kind: u8, mode: u32, size: usize, time: i64) -> [u8; BLOCK] {
    let mut head = [0; BLOCK];
    let mut put = |at: usize, text: &[u8]| head[at..at + text.len()].copy_from_slice(text);
    put(0, name);
    put(100, format!("{:07o}", mode & 0o7777).as_bytes());
    put(108, b"0000000");
    put(116, b"0000000");
    put(124, format!("{size:011o}").as_bytes());
    put(136, format!("{:011o}", time.max(0)).as_bytes());
    put(156, &[kind]);
    put(257, b"ustar\x0000");
    put(265, b"root");
    put(297, b"root");
    put(329, b"0000000");
    put(337, b"0000000");
    head
}

fn seal(head: &mut [u8; BLOCK]) {
    head[148..156].copy_from_slice(b"        ");
    let sum: u32 = head.iter().map(|byte| u32::from(*byte)).sum();
    head[148..156].copy_from_slice(format!("{sum:07o}\0").as_bytes());
}

fn tar(
    items: &[Item],
    commit: Option<ObjectId>,
    time: i64,
    umask: u32,
    out: &mut dyn Write,
) -> Result {
    let mut written = 0;
    let mut put = |head: &mut [u8; BLOCK], data: &[u8]| -> Result {
        seal(head);
        out.write_all(head)?;
        out.write_all(data)?;
        let gap = data.len().next_multiple_of(BLOCK) - data.len();
        out.write_all(&[0; BLOCK][..gap])?;
        written += BLOCK + data.len() + gap;
        Ok(())
    };

    if let Some(commit) = commit {
        let text = extended("comment", commit.to_string().as_bytes());
        let mode = 0o666;
        put(
            &mut head(b"pax_global_header", b'g', mode, text.len(), time),
            &text,
        )?;
    }
    for item in items {
        let is_link = item.mode & 0o170000 == 0o120000;
        let (kind, mode) = match item.mode & 0o170000 {
            0o040000 | 0o160000 => (b'5', 0o777 & !umask),
            0o120000 => (b'2', 0o777),
            _ if item.mode & 0o100 != 0 => (b'0', 0o777 & !umask),
            _ => (b'0', 0o666 & !umask),
        };
        let mut more = Vec::new();
        let path = item.path.as_slice();
        let mut above: &[u8] = b"";
        let mut name = path.to_vec();
        if path.len() > 100 {
            // The last `/` that leaves room for the rest.
            let end = path.len() - usize::from(path.ends_with(b"/"));
            let end = path[..end.min(155) + usize::from(end > 155)]
                .rfind_byte(b'/')
                .unwrap_or(0);
            match end > 0 && path.len() - end - 1 <= 100 {
                true => (above, name) = (&path[..end], path[end + 1..].to_vec()),
                false => {
                    name = format!("{}.data", item.id).into_bytes();
                    more.extend(extended("path", path));
                }
            }
        }
        let mut target = Vec::new();
        if is_link {
            target.clone_from(&item.data);
            if target.len() > 100 {
                target = format!("see {}.paxheader", item.id).into_bytes();
                more.extend(extended("linkpath", &item.data));
            }
        }
        if !more.is_empty() {
            let name = format!("{}.paxheader", item.id);
            let mode = 0o666;
            put(
                &mut head(name.as_bytes(), b'x', mode, more.len(), time),
                &more,
            )?;
        }
        let data: &[u8] = if is_link { b"" } else { &item.data };
        let mut head = head(&name, kind, mode, data.len(), time);
        head[157..157 + target.len()].copy_from_slice(&target);
        head[345..345 + above.len()].copy_from_slice(above);
        put(&mut head, data)?;
    }
    // Two empty blocks, and then up to the size that tapes had.
    let end = (written + 2 * BLOCK).next_multiple_of(20 * BLOCK);
    Ok(out.write_all(&vec![0; end - written])?)
}

/// The date and time as DOS had them, for which `zip` has no zone.
fn dos_time(time: i64) -> (u16, u16) {
    let parts = ristux_programs::dates::parts(time, false);
    let part = |value: i32| u16::try_from(value).unwrap_or(0);
    let date = part(parts.tm_year - 80) << 9 | part(parts.tm_mon + 1) << 5 | part(parts.tm_mday);
    let clock = part(parts.tm_hour) << 11 | part(parts.tm_min) << 5 | part(parts.tm_sec / 2);
    (date, clock)
}

fn zip(
    items: &[Item],
    commit: Option<ObjectId>,
    time: i64,
    level: Option<u32>,
    out: &mut Vec<u8>,
) -> Result {
    let (date, clock) = dos_time(time);
    let mut list = Vec::new();
    let short = |value: usize| u16::try_from(value).unwrap_or(u16::MAX).to_le_bytes();
    let long = |value: usize| u32::try_from(value).map(u32::to_le_bytes);
    let level = level.map_or(flate2::Compression::default(), flate2::Compression::new);
    let too_big = |_| fatal::<()>("the archive is too big for zip").unwrap_err();
    for item in items {
        let kind = item.mode & 0o170000;
        let is_dir = matches!(kind, 0o040000 | 0o160000);
        let mut sum = flate2::Crc::new();
        sum.update(&item.data);
        let mut packer = flate2::write::DeflateEncoder::new(Vec::new(), level);
        packer.write_all(&item.data)?;
        let packed = packer.finish()?;
        let is_packed = kind == 0o100000 && packed.len() < item.data.len();
        let data = if is_packed { &packed } else { &item.data };
        let is_text = kind == 0o100000 && !item.data[..item.data.len().min(8000)].contains(&0);
        // Programs and links need the rights of Unix, which count for other files as well then.
        let rights = match kind {
            0o120000 => item.mode | 0o777,
            _ if item.mode & 0o111 != 0 && !is_dir => item.mode,
            _ => 0,
        };
        let start = out.len();
        let method = if is_packed { 8 } else { 0 };
        let flags = if item.path.is_ascii() { 0 } else { 0x800 };
        let mut common = Vec::new();
        for value in [flags, method, clock, date] {
            common.extend(value.to_le_bytes());
        }
        common.extend(sum.sum().to_le_bytes());
        common.extend(long(data.len()).map_err(too_big)?);
        common.extend(long(item.data.len()).map_err(too_big)?);
        common.extend(short(item.path.len()));
        // An own field has the exact time.
        common.extend(9u16.to_le_bytes());
        let mut stamp = b"UT\x05\x00\x01".to_vec();
        stamp.extend(u32::try_from(time).unwrap_or(0).to_le_bytes());
        out.extend(b"PK\x03\x04\x0a\x00");
        out.extend(&common);
        out.extend(&item.path[..]);
        out.extend(&stamp);
        out.extend(data);
        list.extend(b"PK\x01\x02");
        list.extend(if rights == 0 { [0, 0] } else { [0x17, 3] });
        list.extend([10, 0]);
        list.extend(&common);
        list.extend([0; 4]);
        list.extend(u16::from(is_text).to_le_bytes());
        let outer = match is_dir {
            true => 0x10,
            false => rights << 16 | u32::from(kind == 0o100000 && item.mode & 0o222 == 0),
        };
        list.extend(outer.to_le_bytes());
        list.extend(long(start).map_err(too_big)?);
        list.extend(&item.path[..]);
        list.extend(&stamp);
    }
    let start = out.len();
    let comment = commit.map(|id| id.to_string()).unwrap_or_default();
    out.extend(&list);
    out.extend(b"PK\x05\x06\x00\x00\x00\x00");
    out.extend(short(items.len()));
    out.extend(short(items.len()));
    out.extend(long(list.len()).map_err(too_big)?);
    out.extend(long(start).map_err(too_big)?);
    out.extend(short(comment.len()));
    out.extend(comment.as_bytes());
    Ok(())
}

/// Says which commit an archive was made from.
pub fn commit_of(_words: &[String]) -> Result {
    use io::Read;
    let mut start = Vec::new();
    io::stdin().take(2 * BLOCK as u64).read_to_end(&mut start)?;
    if start.len() < 2 * BLOCK {
        return fatal("git get-tar-commit-id: EOF before reading tar header");
    }
    let text = &start[BLOCK..];
    match text.strip_prefix(b"52 comment=") {
        Some(id) if start[156] == b'g' => {
            println!("{}", id[..40].to_str_lossy());
            Ok(())
        }
        _ => Err(crate::stop::Stop::Status(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_facts_count_their_own_length() {
        assert_eq!(extended("a", b"b"), b"6 a=b\n");
        assert_eq!(extended("path", b"12"), b"11 path=12\n");
        assert_eq!(extended("comment", &[b'0'; 40])[..11], b"52 comment="[..]);
    }
}
