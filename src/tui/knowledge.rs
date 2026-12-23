use super::{
    layout,
    tube::{mix, Canvas},
};
use crate::hub::knowledge::TTL_MAX;
use serde::Deserialize;

/* the terminal's knowledge page as the hub sends it: the list row carries no body */
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub(crate) struct Item {
    pub id: String,
    pub circle: String,
    pub title: String,
    pub status: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub(crate) struct Page {
    pub captured_at: u64,
    pub total: u64,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub(crate) struct Detail {
    pub id: String,
    pub circle: String,
    pub title: String,
    pub body: String,
    pub applies_to: String,
    pub evidence: String,
    pub publisher_peer: String,
    pub publisher_session: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    pub revoke_reason: Option<String>,
    pub revoked_by_peer: Option<String>,
    pub revoked_by_session: Option<String>,
    pub status: String,
}

/* a stored timestamp in local time, so it can be read without doing arithmetic */
pub(super) fn stamp(ts: i64) -> String {
    let local = ts.saturating_add(layout::utc_offset(ts.max(0) as u64));
    let (days, secs) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60
    )
}

/* Howard Hinnant's days-to-civil; no dependency, and correct for every stored row */
pub(super) fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/* a peer and its session; a stored empty session is missing, not a lone slash */
pub(super) fn who(peer: &str, session: Option<&str>) -> String {
    format!(
        "{peer} / {}",
        session.filter(|s| !s.is_empty()).unwrap_or("-")
    )
}

impl Item {
    pub(super) fn left(&self, now: u64) -> u64 {
        if self.status == "active" {
            (self.expires_at.max(0) as u64).saturating_sub(now)
        } else {
            0
        }
    }
    pub(super) fn ended(&self, now: u64) -> &'static str {
        if self.status == "revoked" || self.revoked_at.is_some() {
            "withdrawn"
        } else if self.left(now) == 0 {
            "ended"
        } else {
            ""
        }
    }
}
impl Canvas {
    pub(super) fn fuse_hue(&self, left: u64) -> super::Color {
        match left {
            0..172800 => self.theme.fail,
            172800..604800 => self.theme.wait,
            _ => self.theme.near,
        }
    }
    pub(super) fn fuse(&mut self, y: usize, left: u64) {
        let t = &self.theme.clone();
        let size = ((self.w - 20) as u64 * left.min(TTL_MAX) + TTL_MAX / 2) / TTL_MAX;
        let size = size.max(1) as usize;
        let label = if left < 172800 {
            format!("{} h left", (left + 1800) / 3600)
        } else {
            format!("{} days left", (left + 43200) / 86400)
        };
        let warm = left < 604800;
        let end = if warm { self.fuse_hue(left) } else { t.run };
        let beat = if warm {
            0.7 + 0.3 * (self.t * 2.4).sin()
        } else {
            0.8
        };
        for x in 0..size {
            let tip = (-(size as f64 - 1. - x as f64) / 3.).exp();
            let base = mix(mix(t.near, t.run, x as f64 / 34.), self.back, 0.5);
            self.put(y, 5 + x, "━", |_| mix(base, end, tip * beat), true);
            if warm {
                self.glow(y, 5 + x, end, 0.38 * tip * beat)
            }
        }
        self.put(y, 5 + size, "╸", |_| end, true);
        self.put(
            y,
            7 + size,
            &label,
            |_| if warm { end } else { t.dim },
            false,
        );
    }
}
