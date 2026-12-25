//! `pictures FILE`: shows a picture, and those beside it with the arrow keys.

use std::{
    cell::RefCell,
    env,
    path::{Path, PathBuf},
    rc::Rc,
};

use ristux_shell::{complain, kinds};
use ristux_toolkit::{
    Align, Element, Length, Program, column,
    drawing::{paint::Picture, pictures},
    icon_button, keys, layers, picture, row, run,
    settings::Desktop,
    space, text,
    theme::Paint,
    window::{Key, Options, Window},
};

#[derive(Clone, Debug)]
enum Message {
    Go(isize),
    Fullscreen,
    Close,
}

struct Pictures {
    paths: Vec<PathBuf>,
    current: usize,
    /// Or why it cannot be shown.
    picture: Result<Picture, String>,
    /// The picture in the size of the window, which takes a while to make.
    scaled: RefCell<Option<Rc<Picture>>>,
    desktop: Desktop,
    is_over: bool,
}

fn is_picture(path: &Path) -> bool {
    matches!(kinds::of(path), "image/png" | "image/jpeg")
}

fn read(path: &Path) -> Result<Picture, String> {
    pictures::read(path).map_err(|error| format!("{}: {error}", path.display()))
}

impl Pictures {
    fn new(path: PathBuf) -> Self {
        let directory = path.parent().filter(|it| !it.as_os_str().is_empty());
        let entries = std::fs::read_dir(directory.unwrap_or(Path::new("."))).into_iter();
        let names = entries.flatten().flatten().map(|entry| entry.file_name());
        let paths = names.map(|name| path.with_file_name(name));
        // By their names, because there may be very many.
        let is_shown = |it: &PathBuf| {
            let name = it.file_name().unwrap_or_default().to_string_lossy();
            *it == path || matches!(kinds::by_name(&name), Some("image/png" | "image/jpeg"))
        };
        let mut paths: Vec<PathBuf> = paths.filter(is_shown).collect();
        paths.sort_unstable();
        if !paths.contains(&path) {
            paths = vec![path.clone()];
        }
        let current = paths.iter().position(|it| *it == path).unwrap_or(0);
        Self {
            picture: read(&path),
            paths,
            current,
            scaled: RefCell::new(None),
            desktop: Desktop::default(),
            is_over: false,
        }
    }

    fn fitting(&self, source: &Picture, (width, height): (i32, i32)) -> Rc<Picture> {
        let px = |length| ristux_toolkit::pixels(&self.desktop, length);
        let (width, height) = (px(width).max(1) as f32, px(height).max(1) as f32);
        let (own_width, own_height) = (source.width as f32, source.height as f32);
        // Small ones stay small.
        let scale = (width / own_width).min(height / own_height).min(1.0);
        let size = |own: f32| ((own * scale).round() as i32).max(1);
        let (width, height) = (size(own_width), size(own_height));
        let mut scaled = self.scaled.borrow_mut();
        let is_same = |it: &&Rc<Picture>| (it.width, it.height) == (width, height);
        if let Some(scaled) = scaled.as_ref().filter(is_same) {
            return Rc::clone(scaled);
        }
        let new = match scale {
            1.0 => source.clone(),
            _ => pictures::scaled(source, width, height),
        };
        Rc::clone(scaled.insert(Rc::new(new)))
    }

    fn title(&self) -> String {
        let path = &self.paths[self.current];
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        match &self.picture {
            Ok(picture) => format!("{name} – {} × {}", picture.width, picture.height),
            Err(_) => name.into(),
        }
    }
}

impl Program for Pictures {
    type Message = Message;

    fn view(&self, size: (i32, i32)) -> Element<Message> {
        let shown = match &self.picture {
            Ok(source) => picture(self.fitting(source, size)),
            Err(error) => column([text(&**error).paint(Paint::Dim).wrapped()]).padding(20, 60),
        };
        let mut parts = vec![shown];
        if self.paths.len() > 1 {
            let round = |name, by| {
                icon_button(name, Message::Go(by))
                    .radius(17)
                    .fill(Paint::Panel)
            };
            let sides = [
                round("chevron-left", -1),
                space().wide(),
                round("chevron-right", 1),
            ];
            parts.push(row(sides).wide().padding(0, 10));
        }
        layers(parts)
            .width(Length::Fill)
            .height(Length::Fill)
            .along(Align::Middle)
            .across(Align::Middle)
            .fill(Paint::Field)
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Go(by) => {
                let count = self.paths.len() as isize;
                self.current = (self.current as isize + by).rem_euclid(count) as usize;
                self.picture = read(&self.paths[self.current]);
                *self.scaled.borrow_mut() = None;
                window.set_title(&self.title());
            }
            Message::Fullscreen => window.set_fullscreen(!window.is_fullscreen()),
            Message::Close => match window.is_fullscreen() {
                true => window.set_fullscreen(false),
                false => self.is_over = true,
            },
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        const F11: u16 = 87;
        Some(match key.code {
            keys::RIGHT | keys::DOWN | keys::PAGE_DOWN | keys::SPACE => Message::Go(1),
            keys::LEFT | keys::UP | keys::PAGE_UP | keys::BACKSPACE => Message::Go(-1),
            F11 => Message::Fullscreen,
            _ if key.sign == 'f' => Message::Fullscreen,
            keys::ESCAPE => Message::Close,
            _ => return None,
        })
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.desktop = desktop.clone();
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

fn main() {
    let Some(path) = env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: pictures FILE");
        std::process::exit(2);
    };
    if path.exists() && !is_picture(&path) {
        complain(
            "pictures",
            &format!("{} is neither PNG nor JPEG", path.display()),
        );
        std::process::exit(1);
    }
    let pictures = Pictures::new(path);
    let title = pictures.title();
    let own = pictures.picture.as_ref().map(|it| (it.width, it.height));
    let (width, height) = own.unwrap_or((480, 200));
    let result = run(pictures, |desktop| {
        let px = |length| ristux_toolkit::pixels(desktop, length);
        Window::new(&Options {
            title: &title,
            name: "pictures",
            size: (
                width.clamp(px(320), px(960)),
                height.clamp(px(200), px(640)),
            ),
            smallest: (px(200), px(120)),
        })
    });
    if let Err(error) = result {
        complain("pictures", &error);
        std::process::exit(1);
    }
}
