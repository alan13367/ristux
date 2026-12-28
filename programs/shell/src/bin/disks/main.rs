//! `disks [DEVICE]`: shows the disks and what is on them, and changes that. Everything that it does
//! are commands, which it shows before `sudo` runs them.

mod model;

use std::{
    os::fd::{AsFd, BorrowedFd},
    path::Path,
    time::Duration,
};

use ristux_language::tr;
use ristux_shell::{
    asking::{Answer, Asking, End},
    choosing::{Chooser, What},
    complain,
    errand::output,
    parts::{
        choices, dim, entry, fact, fullness, group, nothing, problem, setting, size, split,
    },
    start,
};
use ristux_toolkit::{
    Element, Length, Program, button, column, field, icon, main_button, pixels, row, run, scroll,
    slider, space, switch, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};
use ristux_volumes::{Watch, ask, describe};

use model::{Drive, Format, Part, Piece, Wanted};

/// How often to look, because disks of the computer say nothing.
const PATIENCE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Task {
    /// Makes one volume of the whole disk.
    Erase,
    /// Makes a new file system on a partition.
    Format,
    /// Makes a partition in a free place.
    Add,
    Unlock,
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Label,
    Passphrase,
    Again,
}

#[derive(Clone, Debug)]
enum Message {
    Show(String),
    Piece(usize),
    Start(Task),
    Stop,
    Type(Entry, String),
    Format(Format),
    Encrypt,
    /// How much of the free place the partition gets, from 0 to 1.
    Share(f32),
    Go,
    Open,
    Close,
    Files(String),
    Check,
    Repair,
    Remove,
    Eject,
    WriteImage,
    SaveImage,
    Chosen,
    Answer(Answer),
    News,
}

#[derive(Default)]
struct Form {
    wanted: Wanted,
    is_encrypted: bool,
    passphrase: String,
    again: String,
    share: f32,
}

struct Disks {
    drives: Vec<Drive>,
    /// The name of the disk that is shown, and the place of the piece in it.
    drive: String,
    piece: usize,
    task: Option<Task>,
    form: Form,
    asking: Asking,
    watch: Option<Watch>,
    /// Whether an image is read from a file, or written to one.
    chooser: Option<(Chooser, bool)>,
    /// What has gone wrong, or has worked.
    note: Option<(bool, String)>,
    /// A volume that was checked, and is damaged.
    damaged: Option<String>,
}

fn me() -> (u32, u32) {
    // SAFETY: these only return numbers.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// The colors of the parts of a disk.
fn color(place: usize) -> Paint {
    use ristux_toolkit::settings::identity::{EMBER, PATINA};
    const COLORS: [u32; 6] = [EMBER, PATINA, 0x4c_8d_ff, 0xd9_b0_2f, 0x8b_6c_ff, 0xe0_5c_a8];
    Paint::Own(0xff00_0000 | COLORS[place % COLORS.len()])
}

impl Disks {
    fn new(wanted: Option<String>) -> Self {
        let mut disks = Self {
            drives: Vec::new(),
            drive: String::new(),
            piece: 0,
            task: None,
            form: Form::default(),
            asking: Asking::default(),
            watch: None,
            chooser: None,
            note: None,
            damaged: None,
        };
        disks.read();
        let wanted = wanted.unwrap_or_default();
        let wanted = wanted.trim_start_matches("/dev/");
        let has_it = |drive: &&Drive| {
            drive.name == wanted || drive.parts.iter().any(|part| part.name == wanted)
        };
        if let Some(drive) = disks.drives.iter().find(has_it) {
            let is_it = |piece: &Piece| match piece {
                Piece::Part(at) => drive.parts[*at].name == wanted,
                Piece::Free(..) => false,
            };
            disks.piece = drive.pieces().iter().position(is_it).unwrap_or(0);
            disks.drive = drive.name.clone();
        }
        disks
    }

    fn read(&mut self) {
        // Without the service, there is only what everybody may know.
        if self.watch.is_none() {
            self.watch = Watch::new().ok();
        }
        let text = describe().ok().filter(|text| !text.is_empty()).unwrap_or_else(|| {
            const COLUMNS: &str = "KNAME,PKNAME,PATH,TYPE,SIZE,PARTN,START,FSTYPE,LABEL,\
                                   MOUNTPOINT,FSSIZE,FSUSED,PTTYPE,RO,MODEL,TRAN";
            output(&["/bin/lsblk", "-P", "-b", "-o", COLUMNS])
        });
        self.drives = model::parse(&text);
        if self.shown().is_none() {
            self.drive = self.drives.first().map(|it| it.name.clone()).unwrap_or_default();
            self.piece = 0;
            self.task = None;
        }
        let count = self.shown().map_or(0, |drive| drive.pieces().len());
        self.piece = self.piece.min(count.saturating_sub(1));
    }

    fn shown(&self) -> Option<&Drive> {
        self.drives.iter().find(|drive| drive.name == self.drive)
    }

    fn piece(&self) -> Option<(&Drive, Piece)> {
        let drive = self.shown()?;
        Some((drive, drive.pieces().get(self.piece)?.clone()))
    }

    fn part(&self) -> Option<(&Drive, &Part)> {
        match self.piece()? {
            (drive, Piece::Part(at)) => Some((drive, &drive.parts[at])),
            _ => None,
        }
    }

    fn say(&mut self, result: Result<String, String>) {
        self.note = match result {
            Ok(text) if text.is_empty() => None,
            Ok(text) => Some((false, text)),
            Err(text) => Some((true, text)),
        };
    }

    /// What somebody has chosen for a new volume.
    fn wanted(&self) -> Result<Wanted, String> {
        let form = &self.form;
        if form.is_encrypted && form.passphrase != form.again {
            return Err(tr!("The two passphrases are not the same.").into());
        }
        let wanted = Wanted {
            passphrase: form.is_encrypted.then(|| form.passphrase.clone()),
            owner: me(),
            ..form.wanted.clone()
        };
        wanted.check()?;
        Ok(wanted)
    }

    fn go(&mut self) {
        let Some(task) = self.task else {
            return;
        };
        if task == Task::Unlock {
            let change = self.part().map(|(_, part)| {
                model::unlock(part, &self.form.passphrase, me())
            });
            self.form.passphrase.clear();
            change.into_iter().for_each(|change| self.asking.ask(change));
            return;
        }
        let wanted = match self.wanted() {
            Ok(wanted) => wanted,
            Err(problem) => {
                self.say(Err(problem));
                return;
            }
        };
        let change = self.piece().and_then(|(drive, piece)| match (task, piece) {
            (Task::Erase, _) => Some(model::erase(drive, &wanted, &size(drive.size))),
            (Task::Format, Piece::Part(at)) => {
                let part = &drive.parts[at];
                Some(model::format(part, &wanted, &size(part.size)))
            }
            (Task::Add, Piece::Free(from, to)) => {
                Some(model::add(drive, (from, to), self.bytes(from, to), &wanted))
            }
            _ => None,
        });
        self.note = None;
        change.into_iter().for_each(|change| self.asking.ask(change));
    }

    /// The size of a new partition, in whole mebibytes.
    fn bytes(&self, from: u64, to: u64) -> u64 {
        const LEAST: u64 = 4 << 20;
        let all = to - from;
        match self.form.share {
            1.0.. => all,
            share => ((all as f64 * f64::from(share)) as u64).max(LEAST.min(all)) >> 20 << 20,
        }
    }

    /// Opens or closes a volume. The service does that for sticks, without a password.
    fn turn(&mut self, opens: bool) {
        let Some((drive, part)) = self.part() else {
            return;
        };
        if drive.is_removable() && !part.is_encrypted() {
            let what = if opens { "mount" } else { "unmount" };
            let answer = ask(what, &part.name).unwrap_or_else(|error| Err(error.to_string()));
            self.say(answer.map(|_| String::new()));
            self.read();
            return;
        }
        let change = match opens {
            true => model::open(part, me()),
            false => model::shut(part),
        };
        self.asking.ask(change);
    }

    fn image(&mut self, reads: bool) {
        let Some(drive) = self.shown() else {
            return;
        };
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
        let name = Path::new(&home).join(format!("{}.img", drive.name));
        let result = match reads {
            true => Chooser::new(What::Open, tr!("The image of a system"), None),
            false => Chooser::new(What::Save, tr!("Save as an image"), Some(&name)),
        };
        match result {
            Ok(chooser) => self.chooser = Some((chooser, reads)),
            Err(error) => self.say(Err(error.to_string())),
        }
    }

    fn image_chosen(&mut self) {
        let Some((chooser, reads)) = self.chooser.take() else {
            return;
        };
        let chosen = chooser.finish();
        let (Some(path), Some(drive)) = (chosen.first(), self.shown()) else {
            return;
        };
        let path = path.to_string_lossy();
        if !reads {
            let change = model::save_image(drive, &path, me());
            self.asking.ask(change);
            return;
        }
        let bytes = std::fs::metadata(&*path).map_or(0, |about| about.len());
        if bytes > drive.size {
            self.say(Err(tr!("The image is larger than the disk.").into()));
            return;
        }
        let change = model::write_image(drive, &path, &size(drive.size));
        self.asking.ask(change);
    }

    // What is shown

    /// All parts of a disk, as wide as they are large.
    fn picture(&self, drive: &Drive, width: i32) -> Element<Message> {
        const LEAST: i32 = 30;
        const GAP: i32 = 3;
        let pieces = drive.pieces();
        let count = pieces.len() as i32;
        let room = (width - GAP * (count - 1) - LEAST * count).max(0);
        let parts = pieces.into_iter().enumerate().map(|(at, piece)| {
            let (bytes, name) = match &piece {
                Piece::Part(at) => (drive.parts[*at].size, drive.parts[*at].title()),
                Piece::Free(from, to) => (to - from, tr!("Free").to_owned()),
            };
            let share = bytes as f64 / drive.size.max(1) as f64;
            let width = LEAST + (f64::from(room) * share) as i32;
            // Names that do not fit only disturb.
            let names = (width > 90).then(|| {
                column([text(name.clone()), dim(size(bytes))]).width(Length::Fixed(width - 20))
            });
            let paint = match piece {
                Piece::Part(at) => color(at),
                Piece::Free(..) => Paint::Border,
            };
            let stripe = space().size(width, 5).fill(paint);
            let label = format!("{name}, {}", size(bytes));
            let body = row(names).height(Length::Fill).padding(0, 10);
            column([stripe, body])
                .size(width, 58)
                .radius(6)
                .fill(if at == self.piece { Paint::Chosen } else { Paint::Raised })
                .border(if at == self.piece { Paint::Accent } else { Paint::Border })
                .label(label)
                .on_click(Message::Piece(at))
        });
        row(parts).gap(GAP)
    }

    fn about_part(&self, drive: &Drive, part: &Part) -> Element<Message> {
        let mut lines = vec![
            fact(tr!("Device"), &*part.path),
            fact(tr!("Kind"), kind_line(part)),
            fact(tr!("Size"), size(part.size)),
        ];
        let shown = part.inside.as_deref().unwrap_or(part);
        if let Some((all, used)) = shown.space.filter(|(all, _)| *all > 0) {
            let share = used as f32 / all as f32;
            let words = tr!("{} of {} used", size(used), size(all));
            let bar = row([text(words).paint(Paint::Dim), fullness(share, 140)]).gap(12);
            lines.push(setting(tr!("Room"), "", bar));
        }
        if let Some(place) = part.open_place() {
            let show = button(tr!("Show files"), Message::Files(place.into()));
            lines.push(setting(tr!("Open at"), place, show));
        }
        let is_own = drive.is_of_system()
            && part.open_place().is_some_and(|place| !place.starts_with("/m"));
        let mut buttons = Vec::new();
        let is_locked = part.is_encrypted() && part.inside.is_none();
        let can_open = matches!(
            &*shown.kind,
            "vfat" | "exfat" | "ext2" | "ext3" | "ext4" | "ntfs"
        );
        if is_locked {
            buttons.push(button(tr!("Unlock…"), Message::Start(Task::Unlock)));
        } else if part.open_place().is_some() || part.inside.is_some() {
            buttons.push(button(tr!("Close"), Message::Close).off(is_own));
        } else if can_open {
            buttons.push(button(tr!("Open"), Message::Open));
        }
        if model::can_check(part) {
            buttons.push(button(tr!("Check"), Message::Check).off(is_own));
        }
        let is_fixed = is_own || drive.is_read_only;
        buttons.push(button(tr!("Format…"), Message::Start(Task::Format)).off(is_fixed));
        if part.number.is_some() {
            buttons.push(button(tr!("Delete"), Message::Remove).off(is_fixed));
        }
        let mut parts = vec![group(lines), row(buttons).gap(8)];
        if self.damaged.as_ref() == Some(&part.name) {
            let repair = main_button(tr!("Repair"), Message::Repair);
            let comment = tr!("What cannot be saved will be lost. A copy before is a good idea.");
            parts.push(group([setting(tr!("This volume is damaged"), comment, repair)]));
        }
        if is_own {
            parts.push(dim(tr!("The system runs from here, so this cannot be changed now.")));
        } else if drive.is_read_only {
            // Such a system only lets the installer write, to the disk that somebody has named.
            let comment = tr!("A system that runs from a stick or a disc changes no disks.");
            parts.push(dim(format!("{} {comment}", tr!("This disk can only be read."))));
        }
        column(parts).gap(14).wide()
    }

    fn about_free(&self, drive: &Drive, bytes: u64) -> Element<Message> {
        let add = main_button(tr!("New partition…"), Message::Start(Task::Add));
        let add = add.off(drive.is_read_only);
        let line = setting(tr!("Free"), &tr!("{} that nothing uses", size(bytes)), add);
        group([line])
    }

    fn form(&self, task: Task) -> Element<Message> {
        let form = &self.form;
        let entry = |value: &str, hint: &str, entry| {
            field(value, hint, move |text| Message::Type(entry, text)).submit(Message::Go)
        };
        let buttons = |go: &str| {
            let cancel = button(tr!("Cancel"), Message::Stop);
            row([space().wide(), cancel, main_button(go, Message::Go)]).gap(8).wide()
        };
        if task == Task::Unlock {
            let passphrase = entry(&form.passphrase, tr!("Passphrase"), Entry::Passphrase);
            let parts = [passphrase.secret().focused(), buttons(tr!("Unlock"))];
            return group([column(parts).gap(12).wide().padding(14, 16)]);
        }
        let label = entry(&form.wanted.label, tr!("Such as Photos"), Entry::Label);
        let formats = [(Format::ExFat, "exFAT"), (Format::Fat, "FAT32"), (Format::Ext3, "ext3")];
        let wanted = form.wanted.format;
        let formats = formats.map(|(it, name)| (name, it == wanted, Message::Format(it)));
        let comment = match wanted {
            Format::ExFat => tr!("For sticks: other systems can read and write it, too"),
            Format::Fat => tr!("For old devices. Files can have up to 4 GB."),
            Format::Ext3 => tr!("For Ristux and Linux. It survives power cuts."),
        };
        let mut lines = vec![
            setting(tr!("Name"), "", label.focused().width(Length::Fixed(240))),
            setting(tr!("File system"), comment, choices(formats)),
        ];
        if let (Task::Add, Some((_, Piece::Free(from, to)))) = (task, self.piece()) {
            let bytes = text(size(self.bytes(from, to))).width(Length::Fixed(64));
            let share = slider(form.share, Message::Share).width(Length::Fixed(170));
            lines.push(setting(tr!("Size"), "", row([share, bytes]).gap(10)));
        }
        lines.push(setting(
            tr!("Encrypt"),
            tr!("Nobody can read it without the passphrase, also not you"),
            switch(form.is_encrypted, Message::Encrypt),
        ));
        if form.is_encrypted {
            let one = entry(&form.passphrase, tr!("Passphrase"), Entry::Passphrase);
            let two = entry(&form.again, tr!("The passphrase again"), Entry::Again);
            lines.push(row([one.secret(), two.secret()]).gap(10).wide().padding(12, 16));
        }
        lines.push(row([buttons(tr!("Continue"))]).wide().padding(12, 16));
        group(lines)
    }

    fn content(&self, width: i32) -> Element<Message> {
        const MARGIN: i32 = 24;
        let Some((drive, piece)) = self.piece() else {
            let comment = tr!("This computer has none that Ristux can use");
            return nothing("hard-drive", tr!("No disks"), comment);
        };
        let bus = match &*drive.bus {
            "usb" => "USB",
            "sata" => "SATA",
            "nvme" => "NVMe",
            "card" => tr!("Memory card"),
            "virtio" => "VirtIO",
            other => other,
        };
        let table = match &*drive.table {
            "gpt" => "GPT",
            "dos" => "MBR",
            _ => tr!("no partitions"),
        };
        let about = [&*drive.path, &*size(drive.size), bus, table].join(" · ");
        let names = column([title(drive.title()).text_size(20.0), dim(about)]).gap(2).wide();
        let is_locked = drive.is_of_system() || drive.is_read_only;
        let mut tools = Vec::new();
        if drive.is_removable() && !drive.is_of_system() {
            tools.push(button(tr!("Eject"), Message::Eject));
        }
        tools.push(button(tr!("Erase…"), Message::Start(Task::Erase)).off(is_locked));
        let mut parts = vec![row([names, row(tools).gap(8)]).gap(16).wide()];
        match &self.note {
            Some((true, text)) => parts.push(problem(&**text)),
            Some((false, words)) => {
                let sign = icon("circle-check", 18).paint(Paint::Accent);
                parts.push(row([sign, text(&**words).wrapped().wide()]).gap(12).wide());
            }
            None => {}
        }
        parts.push(self.picture(drive, width - 2 * MARGIN));
        parts.push(match (self.task, &piece) {
            (Some(task), _) => {
                let what = match (task, &piece) {
                    (Task::Erase, _) => tr!("Erase {}", drive.name),
                    (Task::Add, _) => tr!("New partition").into(),
                    (Task::Format, Piece::Part(at)) => tr!("Format {}", drive.parts[*at].name),
                    (_, Piece::Part(at)) => tr!("Unlock {}", drive.parts[*at].name),
                    _ => String::new(),
                };
                column([title(what), self.form(task)]).gap(10).wide()
            }
            (None, Piece::Part(at)) => self.about_part(drive, &drive.parts[*at]),
            (None, Piece::Free(from, to)) => self.about_free(drive, to - from),
        });
        if self.task.is_none() {
            let write = button(tr!("Choose…"), Message::WriteImage);
            let write = write.off(is_locked);
            let save = button(tr!("Save…"), Message::SaveImage);
            parts.push(group([
                setting(
                    tr!("Write an image"),
                    tr!("Makes a stick from which computers start, from an .iso or .img file"),
                    write,
                ),
                setting(tr!("Save as an image"), tr!("Copies the whole disk into a file"), save),
            ]));
        }
        scroll(column(parts).gap(16).wide().padding(20, MARGIN))
    }
}

fn kind_line(part: &Part) -> String {
    match &part.inside {
        Some(inside) => format!("{} · {}", part.kind_name(), inside.kind_name()),
        None if part.purpose.is_empty() || part.purpose == part.label => part.kind_name(),
        None => format!("{} · {}", part.kind_name(), part.purpose),
    }
}

impl Program for Disks {
    type Message = Message;

    fn view(&self, (width, _): (i32, i32)) -> Element<Message> {
        const SIDE: i32 = 227;
        let drives = self.drives.iter().map(|drive| {
            let is_shown = drive.name == self.drive;
            let show = Message::Show(drive.name.clone());
            entry(drive.icon(), &drive.title(), is_shown, show)
        });
        let all = split(drives, self.content((width - SIDE).max(200)));
        self.asking.over(all, Message::Answer)
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        self.asking.key(key, is_typing).map(Message::Answer)
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let asking = self.asking.file().into_iter();
        let chooser = self.chooser.iter().filter_map(|(chooser, _)| chooser.file());
        let watch = self.watch.iter().map(AsFd::as_fd);
        asking
            .map(|it| (it, Message::Answer(Answer::News)))
            .chain(chooser.map(|it| (it, Message::Chosen)))
            .chain(watch.map(|it| (it, Message::News)))
            .collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        Some((PATIENCE, Message::News))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Show(name) => {
                (self.drive, self.piece, self.task, self.note) = (name, 0, None, None);
                self.read();
            }
            Message::Piece(at) => (self.piece, self.task) = (at, None),
            Message::Start(task) => {
                self.note = None;
                self.task = Some(task);
                self.form = Form { share: 1.0, ..Form::default() };
                // Disks that stay in the computer are not for other systems.
                if self.shown().is_some_and(|drive| !drive.is_removable()) {
                    self.form.wanted.format = Format::Ext3;
                }
            }
            Message::Stop => self.task = None,
            Message::Type(entry, text) => match entry {
                Entry::Label => self.form.wanted.label = text,
                Entry::Passphrase => self.form.passphrase = text,
                Entry::Again => self.form.again = text,
            },
            Message::Format(format) => self.form.wanted.format = format,
            Message::Encrypt => self.form.is_encrypted ^= true,
            Message::Share(share) => self.form.share = share,
            Message::Go => self.go(),
            Message::Open => self.turn(true),
            Message::Close => self.turn(false),
            Message::Files(place) => {
                if let Err(error) = start::start(&["/bin/files".into(), place], None) {
                    self.say(Err(error.to_string()));
                }
            }
            Message::Check => {
                let change = self.part().map(|(_, part)| model::check(part));
                change.into_iter().for_each(|change| self.asking.ask(change));
            }
            Message::Repair => {
                let change = self.part().map(|(_, part)| model::repair(part));
                change.into_iter().for_each(|change| self.asking.ask(change));
            }
            Message::Remove => {
                let change = self.part().map(|(drive, part)| {
                    model::remove(drive, part, &size(part.size))
                });
                change.into_iter().for_each(|change| self.asking.ask(change));
            }
            Message::Eject => {
                let name = self.drive.clone();
                let answer = ask("eject", &name).unwrap_or_else(|error| Err(error.to_string()));
                self.say(answer.map(|_| tr!("{} can be pulled out now", name)));
                self.read();
            }
            Message::WriteImage => self.image(true),
            Message::SaveImage => self.image(false),
            Message::Chosen => self.image_chosen(),
            Message::Answer(answer) => {
                let part = self.part().map(|(_, part)| part.name.clone());
                match self.asking.update(answer) {
                    Some(End::Done(text)) => {
                        let is_damaged = text == model::DAMAGED;
                        self.damaged = part.filter(|_| is_damaged);
                        self.task = None;
                        self.say(Ok(if is_damaged { String::new() } else { text }));
                    }
                    Some(End::Refused(text)) => self.say(Err(text)),
                    Some(End::Failed) => {}
                    None => return,
                }
                self.read();
            }
            Message::News => {
                if self.watch.as_mut().is_some_and(|watch| watch.news().is_err()) {
                    self.watch = None;
                }
                if !self.asking.is_working() {
                    self.read();
                }
            }
        }
    }
}

fn main() {
    let disks = Disks::new(std::env::args().nth(1));
    let result = run(disks, |desktop| {
        Window::new(&Options {
            title: tr!("Disks"),
            name: "disks",
            size: (pixels(desktop, 860), pixels(desktop, 620)),
            smallest: (pixels(desktop, 640), pixels(desktop, 420)),
        })
    });
    if let Err(error) = result {
        complain("disks", &error);
        std::process::exit(1);
    }
}
