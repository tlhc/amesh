use ratatui::style::Color;
use std::collections::HashMap;
use std::path::Path;

/* one colour per role on the screen; the default is the design's palette */
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    pub title: Color,
    pub dim: Color,
    pub done: Color,
    pub run: Color,
    pub fail: Color,
    pub wait: Color,
    pub near: Color,
    extra: [Color; 3],
}

pub(crate) const KEYS: [&str; 12] = [
    "text",
    "title",
    "dim",
    "line",
    "done",
    "run",
    "fail",
    "wait",
    "worker",
    "near",
    "select",
    "select_bg",
];

impl Default for Theme {
    fn default() -> Self {
        Self {
            title: Color::Rgb(0xf4, 0xf6, 0xfc),
            dim: Color::Rgb(0x84, 0x8c, 0xa0),
            done: Color::Rgb(0x6e, 0xec, 0xb0),
            run: Color::Rgb(0x68, 0xe0, 0xff),
            fail: Color::Rgb(0xff, 0x54, 0x5e),
            wait: Color::Rgb(0xff, 0xb6, 0x40),
            near: Color::Rgb(0x8e, 0x7a, 0xff),
            extra: [
                Color::Rgb(208, 132, 255),
                Color::Rgb(112, 152, 255),
                Color::Rgb(255, 142, 214),
            ],
        }
    }
}

impl Theme {
    pub(super) fn agent(&self, index: usize) -> Color {
        let [orchid, azure, rose] = self.extra;
        [orchid, self.run, self.done, azure, rose, self.near][index % 6]
    }
    pub fn base(back: [u8; 3]) -> Self {
        if back.into_iter().map(u16::from).sum::<u16>() <= 400 {
            return Self::default();
        }
        Self {
            title: Color::Rgb(16, 18, 26),
            dim: Color::Rgb(112, 118, 134),
            fail: Color::Rgb(206, 32, 52),
            wait: Color::Rgb(176, 104, 0),
            run: Color::Rgb(0, 126, 178),
            near: Color::Rgb(92, 66, 214),
            extra: [
                Color::Rgb(146, 52, 206),
                Color::Rgb(36, 88, 214),
                Color::Rgb(200, 40, 140),
            ],
            done: Color::Rgb(0, 140, 88),
        }
    }

    fn slot(&mut self, key: &str) -> Option<&mut Color> {
        Some(match key {
            "title" => &mut self.title,
            "dim" => &mut self.dim,
            "done" => &mut self.done,
            "run" => &mut self.run,
            "fail" => &mut self.fail,
            "wait" => &mut self.wait,
            "near" => &mut self.near,
            _ => return None,
        })
    }

    /* a JSON object of role to colour ("#rrggbb", a 256-colour index, an ANSI name or
    "reset"); roles it leaves out keep the default */
    pub fn load(path: &Path) -> Result<HashMap<String, Color>, String> {
        let at = |error: String| format!("{}: {error}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| at(e.to_string()))?;
        let map: HashMap<String, serde_json::Value> =
            serde_json::from_str(&text).map_err(|e| at(e.to_string()))?;
        let mut colors = HashMap::new();
        for (key, value) in map {
            if !KEYS.contains(&key.as_str()) {
                return Err(at(format!(
                    "unknown colour role {key}; roles: {}",
                    KEYS.join(" ")
                )));
            }
            let text = value
                .as_str()
                .ok_or_else(|| at(format!("{key}: {value} is not a colour string")))?;
            let color = text
                .parse()
                .map_err(|_| at(format!("{key}: {text} is not a colour")))?;
            colors.insert(key, color);
        }
        Ok(colors)
    }

    pub fn with(mut self, colors: HashMap<String, Color>) -> Self {
        for (key, color) in colors {
            if let Some(slot) = self.slot(&key) {
                *slot = color;
            }
        }
        self
    }

    /* a terminal without 24-bit colour gets the nearest colour of the 256 */
    pub fn indexed(mut self) -> Self {
        let index = |slot: &mut Color| {
            if let Color::Rgb(r, g, b) = *slot {
                *slot = Color::Indexed(nearest(r, g, b));
            }
        };
        self.extra.iter_mut().for_each(index);
        for key in KEYS {
            let Some(slot) = self.slot(key) else { continue };
            index(slot);
        }
        self
    }
}

/* the nearest by distance of xterm's 6x6x6 cube (steps 0, 95, 135, 175, 215, 255) and its
grey ramp (8, 18, .. 238), which holds the dark greys the cube lacks */
fn nearest(r: u8, g: u8, b: u8) -> u8 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let rgb = [r, g, b].map(i32::from);
    let dist = |c: [i32; 3]| (0..3).map(|i| (c[i] - rgb[i]).pow(2)).sum::<i32>();
    let level = |v: i32| {
        (0..6)
            .min_by_key(|i| (STEPS[*i] - v).abs())
            .expect("six steps")
    };
    let [lr, lg, lb] = rgb.map(level);
    let cube = (16 + 36 * lr + 6 * lg + lb) as u8;
    let cube_d = dist([STEPS[lr], STEPS[lg], STEPS[lb]]);
    let grey = (0..24)
        .min_by_key(|k| dist([8 + 10 * k; 3]))
        .expect("24 greys");
    if dist([8 + 10 * grey; 3]) < cube_d {
        232 + grey as u8
    } else {
        cube
    }
}
