//! Night mode for the Avalon Nano 3S: the front lights off and the screen
//! off, as one switch, the way Canaan's own firmware and the Avalon app have
//! it ("ledmode 1": LEDs off and the display asleep).
//!
//! Turning it on remembers the page the screen was showing and the light
//! effect, then shows the `off` page (black, backlight off; see
//! `nano3s_ui/c_driver/driver.c`) and sets the lights to `off`. Turning it off
//! puts both back. The remembered state lives in [`NIGHT_CONF_PATH`], so night
//! mode survives a restart (the `off` page is saved like any other page) and
//! can still be undone after one.
//!
//! The front button still works at night: a press wakes the screen to the
//! summary page (`fb_hijack/src/fb_button.rs`); the lights stay off until night
//! mode is turned off.
//!
//! The logic here is kept apart from the board's file and IPC plumbing
//! ([`NightIo`]) so it can be tested on any host.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Where night mode keeps what to put back (the writable /data partition).
pub(crate) const NIGHT_CONF_PATH: &str = "/data/userconfig/night.conf";

/// The screen page that blanks the panel and switches its backlight off.
pub(crate) const OFF_PAGE: &str = "off";

/// What a page or effect falls back to when nothing was remembered.
const DEFAULT_PAGE: &str = "nano3s";
const DEFAULT_EFFECT: &str = "auto";

/// Request body for `PATCH /api/v0/night`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct NightRequest {
    /// `true` turns the lights and the screen off; `false` puts them back.
    pub on: bool,
}

/// Response body for `GET`/`PATCH /api/v0/night`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
pub struct NightState {
    /// Night mode is on: the screen is on the `off` page.
    pub on: bool,
    /// The screen was woken with the front button while night mode is on
    /// (the lights are still off; turning night mode off puts them back).
    pub woken: bool,
}

/// What night mode needs from the board: the screen page and the light
/// effect, read and set, and somewhere to keep what to put back.
pub(crate) trait NightIo {
    fn page(&self) -> String;
    fn set_page(&mut self, page: &str) -> Result<(), String>;
    fn effect(&self) -> String;
    fn set_effect(&mut self, effect: &str) -> Result<(), String>;
    /// The remembered state, `None` when night mode isn't on.
    fn load(&self) -> Option<String>;
    fn store(&mut self, conf: &str) -> Result<(), String>;
    fn clear(&mut self);
}

fn conf_value<'a>(conf: &'a str, key: &str) -> Option<&'a str> {
    conf.lines()
        .find_map(|l| {
            l.split_once('=')
                .filter(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim())
        })
        .filter(|v| !v.is_empty())
}

/// Night mode's state now.
pub(crate) fn state(io: &impl NightIo) -> NightState {
    let off = io.page().trim() == OFF_PAGE;
    let remembered = io.load().is_some();
    NightState {
        on: off,
        woken: !off && remembered,
    }
}

/// Turns night mode on or off. Turning it on twice, or off when it isn't
/// on, changes nothing.
pub(crate) fn set(io: &mut impl NightIo, on: bool) -> Result<NightState, String> {
    if on {
        if io.load().is_none() {
            let page = io.page();
            let page = page.trim();
            // Never remember the off page itself as the one to go back to.
            let page = if page.is_empty() || page == OFF_PAGE {
                DEFAULT_PAGE
            } else {
                page
            };
            let effect = io.effect();
            let effect = if effect.trim().is_empty() || effect.trim() == "off" {
                DEFAULT_EFFECT
            } else {
                effect.trim()
            };
            io.store(&format!("page={page}\neffect={effect}\n"))?;
        }
        io.set_effect("off")?;
        io.set_page(OFF_PAGE)?;
    } else if let Some(conf) = io.load() {
        let effect = conf_value(&conf, "effect")
            .unwrap_or(DEFAULT_EFFECT)
            .to_string();
        let page = conf_value(&conf, "page")
            .unwrap_or(DEFAULT_PAGE)
            .to_string();
        io.set_effect(&effect)?;
        // A screen already woken with the button keeps the page it's on.
        if io.page().trim() == OFF_PAGE {
            io.set_page(&page)?;
        }
        io.clear();
    } else if io.page().trim() == OFF_PAGE {
        // Off page chosen directly (not through night mode): just wake it.
        io.set_page(DEFAULT_PAGE)?;
    }
    Ok(state(io))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        page: String,
        effect: String,
        conf: Option<String>,
        writes: Vec<String>,
    }

    impl NightIo for Fake {
        fn page(&self) -> String {
            self.page.clone()
        }
        fn set_page(&mut self, page: &str) -> Result<(), String> {
            self.writes.push(format!("page {page}"));
            self.page = page.into();
            Ok(())
        }
        fn effect(&self) -> String {
            self.effect.clone()
        }
        fn set_effect(&mut self, effect: &str) -> Result<(), String> {
            self.writes.push(format!("effect {effect}"));
            self.effect = effect.into();
            Ok(())
        }
        fn load(&self) -> Option<String> {
            self.conf.clone()
        }
        fn store(&mut self, conf: &str) -> Result<(), String> {
            self.conf = Some(conf.into());
            Ok(())
        }
        fn clear(&mut self) {
            self.conf = None;
        }
    }

    fn fake(page: &str, effect: &str) -> Fake {
        Fake {
            page: page.into(),
            effect: effect.into(),
            ..Default::default()
        }
    }

    #[test]
    fn on_then_off_puts_everything_back() {
        let mut f = fake("ip", "breathe");
        assert_eq!(
            set(&mut f, true).unwrap(),
            NightState {
                on: true,
                woken: false
            }
        );
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("off", "off"));
        assert_eq!(
            set(&mut f, false).unwrap(),
            NightState {
                on: false,
                woken: false
            }
        );
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("ip", "breathe"));
        assert!(f.conf.is_none());
    }

    #[test]
    fn on_twice_keeps_the_first_memory() {
        let mut f = fake("plasma", "christmas");
        set(&mut f, true).unwrap();
        set(&mut f, true).unwrap();
        set(&mut f, false).unwrap();
        assert_eq!(
            (f.page.as_str(), f.effect.as_str()),
            ("plasma", "christmas")
        );
    }

    #[test]
    fn off_when_not_on_changes_nothing() {
        let mut f = fake("nano3s", "auto");
        assert_eq!(set(&mut f, false).unwrap(), NightState::default());
        assert!(f.writes.is_empty());
    }

    #[test]
    fn woken_by_the_button_keeps_its_page_and_gets_its_lights_back() {
        let mut f = fake("custom", "solid");
        set(&mut f, true).unwrap();
        f.page = "nano3s".into(); // the front button
        assert_eq!(
            state(&f),
            NightState {
                on: false,
                woken: true
            }
        );
        set(&mut f, false).unwrap();
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("nano3s", "solid"));
    }

    #[test]
    fn never_remembers_off_as_the_way_back() {
        let mut f = fake("off", "off");
        set(&mut f, true).unwrap();
        set(&mut f, false).unwrap();
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("nano3s", "auto"));
    }

    #[test]
    fn off_page_chosen_directly_is_woken() {
        let mut f = fake("off", "breathe");
        set(&mut f, false).unwrap();
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("nano3s", "breathe"));
    }

    #[test]
    fn a_damaged_memory_falls_back_to_the_defaults() {
        let mut f = fake("off", "off");
        f.conf = Some("garbage\n".into());
        set(&mut f, false).unwrap();
        assert_eq!((f.page.as_str(), f.effect.as_str()), ("nano3s", "auto"));
    }
}
