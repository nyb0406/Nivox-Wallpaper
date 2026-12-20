use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum CursorEffectKind {
    #[default]
    None,
    GlowTrail,
    StardustSparkles,
    RippleRings,
    PulseHalo,
    FloatingOrbs,
    MiniConstellation,
    MagneticOrbit,
    ElectricArc,
    PetalDrift,
    AuroraMist,
}

impl CursorEffectKind {
    pub const ALL: [Self; 11] = [
        Self::None,
        Self::GlowTrail,
        Self::StardustSparkles,
        Self::RippleRings,
        Self::PulseHalo,
        Self::FloatingOrbs,
        Self::MiniConstellation,
        Self::MagneticOrbit,
        Self::ElectricArc,
        Self::PetalDrift,
        Self::AuroraMist,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None (Off)",
            Self::GlowTrail => "Glow Trail",
            Self::StardustSparkles => "Stardust Sparkles",
            Self::RippleRings => "Ripple Rings",
            Self::PulseHalo => "Pulse Halo",
            Self::FloatingOrbs => "Floating Orbs",
            Self::MiniConstellation => "Mini Constellation",
            Self::MagneticOrbit => "Magnetic Orbit",
            Self::ElectricArc => "Electric Arc",
            Self::PetalDrift => "Petal Drift",
            Self::AuroraMist => "Aurora Mist",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::None => "Overlay hidden and mouse tracking stopped (near-zero CPU/GPU).",
            Self::GlowTrail => {
                "Silky Catmull-Rom tapered ribbon with dual-layer glow following cursor velocity."
            }
            Self::StardustSparkles => "Twinkling particle burst trailing cursor movement.",
            Self::RippleRings => "Concentric expanding translucent rings on movement and clicks.",
            Self::PulseHalo => "Soft glowing aura anchored to the cursor that expands on click.",
            Self::FloatingOrbs => "Glowing embers drifting upward and fading from the cursor path.",
            Self::MiniConstellation => "Drifting dots near the cursor connected by faint lines.",
            Self::MagneticOrbit => {
                "Glowing satellites orbiting the cursor with velocity-stretched arcs."
            }
            Self::ElectricArc => {
                "Crisp minimal neon micro-bolts crackling along movement and clicks."
            }
            Self::PetalDrift => "Soft rotating diamond petals drifting gently off the cursor path.",
            Self::AuroraMist => {
                "Ultra-soft dual-tint nebula puffs blooming gently behind the cursor."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum OverlayScope {
    #[default]
    DesktopOnly,
    Everywhere,
}

impl OverlayScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::DesktopOnly => "Desktop Only (with wallpaper)",
            Self::Everywhere => "Everywhere (global overlay)",
        }
    }
}

pub const CURSOR_COLOR_PRESETS: [(&str, u32); 6] = [
    ("Violet", 0x9C5AFF),
    ("Cyan", 0x22D3EE),
    ("Rose", 0xFB7185),
    ("Amber", 0xFBBF24),
    ("Emerald", 0x34D399),
    ("Ice", 0xE2E8F0),
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct CursorSettings {
    pub effect: CursorEffectKind,
    pub last_active_effect: CursorEffectKind,
    pub scope: OverlayScope,
    pub accent_color: u32,
    pub size: f32,
    pub opacity: f32,
    pub speed: f32,
    pub pause_on_fullscreen: bool,
}

impl Default for CursorSettings {
    fn default() -> Self {
        Self {
            effect: CursorEffectKind::None,
            last_active_effect: CursorEffectKind::GlowTrail,
            scope: OverlayScope::DesktopOnly,
            accent_color: CURSOR_COLOR_PRESETS[0].1,
            size: 1.0,
            opacity: 0.85,
            speed: 1.0,
            pause_on_fullscreen: true,
        }
    }
}

impl CursorSettings {
    pub fn clamp(&mut self) {
        self.size = self.size.clamp(0.5, 2.5);
        self.opacity = self.opacity.clamp(0.1, 1.0);
        self.speed = self.speed.clamp(0.3, 2.5);
        self.accent_color &= 0x00FF_FFFF;
        if self.last_active_effect == CursorEffectKind::None {
            self.last_active_effect = CursorEffectKind::GlowTrail;
        }
    }

    pub fn set_effect(&mut self, effect: CursorEffectKind) {
        if effect != CursorEffectKind::None {
            self.last_active_effect = effect;
        }
        self.effect = effect;
    }

    /// Toggles between None and the last active effect; returns the new active state.
    pub fn toggle_enabled(&mut self) -> bool {
        if self.effect == CursorEffectKind::None {
            let next = if self.last_active_effect == CursorEffectKind::None {
                CursorEffectKind::GlowTrail
            } else {
                self.last_active_effect
            };
            self.effect = next;
            true
        } else {
            self.last_active_effect = self.effect;
            self.effect = CursorEffectKind::None;
            false
        }
    }

    pub fn reset_defaults(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_defaults_and_toggle() {
        let mut settings = CursorSettings::default();
        assert_eq!(settings.effect, CursorEffectKind::None);
        assert_eq!(settings.scope, OverlayScope::DesktopOnly);
        assert_eq!(CursorEffectKind::ALL.len(), 11);
        assert!(settings.toggle_enabled());
        assert_eq!(settings.effect, CursorEffectKind::GlowTrail);
        settings.set_effect(CursorEffectKind::AuroraMist);
        assert!(!settings.toggle_enabled());
        assert_eq!(settings.effect, CursorEffectKind::None);
        assert!(settings.toggle_enabled());
        assert_eq!(settings.effect, CursorEffectKind::AuroraMist);
    }
}
