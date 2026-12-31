//! Where the island sits, as data: the edge it is anchored to, how far from
//! it, its corner and fillet shape and which way it grows. Motion and view
//! read these and are otherwise the same for every placement.

use rune::ScreenEdge;

/// The tab an attached island shows as it comes out of its edge.
const TAB: (f32, f32) = (64.0, 12.0);
/// The dot a floating island appears as and closes back into.
const DOT: f32 = 14.0;
/// How long the tab shows before the island springs open; a floating dot
/// holds a little longer, so it reads as a dot before it opens.
const TAB_HOLD: f64 = 0.18;
const DOT_HOLD: f64 = 0.28;
/// How far a floating island sits from the bottom edge.
const FLOAT_GAP: f32 = 28.0;
/// What a screen recording's bar takes above [`FLOAT_GAP`]: 40 points, and 20
/// clear of it (`docs/capture.md`).
const BAR: f32 = 60.0;
/// The same for its card: up to 64 points, and 12 clear of it.
const CARD: f32 = 76.0;
/// The concave fillets where an attached island leaves its edge.
pub(super) const FILLET: f32 = 10.0;

/// What a screen recording has in the island's place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Toolbar {
    #[default]
    Gone,
    /// The buttons while recording, or the progress after it.
    Bar,
    /// The card at the end, which can be taller.
    Card,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    /// A capsule above the bottom edge, clear of it.
    #[default]
    Floating,
    /// Standing on the bottom edge.
    Bottom,
    /// Hung from the top edge.
    Top,
}

impl Placement {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "floating" => Some(Self::Floating),
            "bottom" => Some(Self::Bottom),
            "top" => Some(Self::Top),
            _ => None,
        }
    }

    /// The screen edge the overlay surface is anchored to.
    pub(super) fn edge(self) -> ScreenEdge {
        match self {
            Self::Top => ScreenEdge::Top,
            Self::Bottom | Self::Floating => ScreenEdge::Bottom,
        }
    }

    /// Whether the island is part of the edge: square where it meets it,
    /// blended in by concave fillets, and grown out of it rather than faded.
    pub(super) fn attached(self) -> bool {
        self != Self::Floating
    }

    /// The gap between the screen edge and the island, inside the surface.
    pub(super) fn gap(self) -> f32 {
        if self.attached() { 0.0 } else { FLOAT_GAP }
    }

    /// How far the island moves up to stand clear of a screen recording's
    /// toolbar. One on the bottom edge goes where a floating one does, which
    /// is further for it: the toolbar doesn't start at the edge.
    pub(super) fn lift(self, toolbar: Toolbar) -> f32 {
        let over = match toolbar {
            Toolbar::Gone => return 0.0,
            Toolbar::Bar => BAR,
            Toolbar::Card => CARD,
        };
        match self {
            Self::Floating => over,
            Self::Bottom => FLOAT_GAP + over,
            Self::Top => 0.0,
        }
    }

    /// What the island is and how far it is lifted, with or without a
    /// `toolbar` in its place: off its edge, one on the bottom edge is a
    /// floating one.
    pub(super) fn stand(self, toolbar: Toolbar) -> (Self, f32) {
        match self {
            Self::Bottom if toolbar != Toolbar::Gone => (Self::Floating, self.lift(toolbar)),
            _ => (self, self.lift(toolbar)),
        }
    }

    /// The direction away from the edge on screen: 1 down, -1 up.
    pub(super) fn away(self) -> f32 {
        match self {
            Self::Top => 1.0,
            Self::Bottom | Self::Floating => -1.0,
        }
    }

    /// The island's top within a surface `surface_h` tall, `raised` points
    /// further from the edge than its usual place.
    pub(super) fn top(self, height: f32, surface_h: f32, raised: f32) -> f32 {
        match self {
            Self::Top => self.gap() + raised,
            Self::Bottom | Self::Floating => surface_h - self.gap() - height - raised,
        }
    }

    /// Corner radii, `[top_left, top_right, bottom_right, bottom_left]`:
    /// square against the edge, `radius` everywhere else. An island `raised`
    /// off the bottom edge rounds off once its fillets have gone.
    pub(super) fn corners(self, radius: f32, raised: f32) -> [f32; 4] {
        match self {
            Self::Top => [0.0, 0.0, radius, radius],
            Self::Bottom => {
                let foot = (raised - FILLET).clamp(0.0, radius);
                [radius, radius, foot, foot]
            }
            Self::Floating => [radius; 4],
        }
    }

    /// The size of the fillets either side of an island `height` tall and
    /// `raised` off its edge: they draw in as it leaves.
    pub(super) fn fillet(self, height: f32, raised: f32) -> f32 {
        match self {
            Self::Top => FILLET.min(height * 0.5),
            Self::Bottom => (FILLET - raised).min(height * 0.5).max(0.0),
            Self::Floating => 0.0,
        }
    }

    /// The size the island starts from and goes back to: no height inside
    /// the edge, or a dot.
    pub(super) fn seed(self) -> (f32, f32) {
        if self.attached() {
            (TAB.0, 0.0)
        } else {
            (DOT, DOT)
        }
    }

    /// The size it holds for a moment before it springs open.
    pub(super) fn tab(self) -> (f32, f32) {
        if self.attached() { TAB } else { (DOT, DOT) }
    }

    /// How long it holds that size.
    pub(super) fn tab_hold(self) -> f64 {
        if self.attached() { TAB_HOLD } else { DOT_HOLD }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE_H: f32 = 132.0;

    #[test]
    fn placements_parse_by_name() {
        assert_eq!(Placement::parse("top"), Some(Placement::Top));
        assert_eq!(Placement::parse("bottom"), Some(Placement::Bottom));
        assert_eq!(Placement::parse("floating"), Some(Placement::Floating));
        assert_eq!(Placement::parse("left"), None);
        assert_eq!(Placement::default(), Placement::Floating);
    }

    #[test]
    fn top_hangs_from_the_top_edge_and_grows_down() {
        let top = Placement::Top;
        assert_eq!(top.edge(), ScreenEdge::Top);
        assert!(top.attached());
        assert_eq!(top.top(40.0, SURFACE_H, 0.0), 0.0);
        assert_eq!(top.away(), 1.0);
        assert_eq!(top.corners(20.0, 0.0), [0.0, 0.0, 20.0, 20.0]);
        assert_eq!(top.seed().1, 0.0);
    }

    #[test]
    fn bottom_mirrors_top_against_the_bottom_edge() {
        let bottom = Placement::Bottom;
        assert_eq!(bottom.edge(), ScreenEdge::Bottom);
        assert!(bottom.attached());
        assert_eq!(bottom.top(40.0, SURFACE_H, 0.0), SURFACE_H - 40.0);
        assert_eq!(
            bottom.top(64.0, SURFACE_H, 0.0),
            SURFACE_H - 64.0,
            "grows up"
        );
        assert_eq!(bottom.away(), -Placement::Top.away());
        assert_eq!(bottom.corners(20.0, 0.0), [20.0, 20.0, 0.0, 0.0]);
        assert_eq!(bottom.seed(), Placement::Top.seed());
        assert_eq!(bottom.tab(), Placement::Top.tab());
    }

    #[test]
    fn floating_is_a_round_capsule_clear_of_the_bottom_edge() {
        let floating = Placement::Floating;
        assert_eq!(floating.edge(), ScreenEdge::Bottom);
        assert!(!floating.attached(), "no fillets");
        assert_eq!(
            floating.top(40.0, SURFACE_H, 0.0),
            SURFACE_H - FLOAT_GAP - 40.0
        );
        assert_eq!(floating.corners(20.0, 0.0), [20.0; 4]);
        let (width, height) = floating.seed();
        assert!(width == height && height > 0.0, "starts as a dot");
    }

    #[test]
    fn a_lifted_island_stands_clear_of_the_bar_and_of_the_tallest_card() {
        for (toolbar, height, clear) in [(Toolbar::Bar, 40.0, 20.0), (Toolbar::Card, 64.0, 12.0)] {
            let bottom_of = |placement: Placement| {
                SURFACE_H - placement.top(40.0, SURFACE_H, placement.lift(toolbar)) - 40.0
            };
            assert_eq!(bottom_of(Placement::Floating), 28.0 + height + clear);
            assert_eq!(
                bottom_of(Placement::Bottom),
                bottom_of(Placement::Floating),
                "off its edge it goes where a floating one does"
            );
            assert_eq!(
                Placement::Bottom.stand(toolbar),
                (Placement::Floating, Placement::Bottom.lift(toolbar))
            );
            assert_eq!(Placement::Top.stand(toolbar), (Placement::Top, 0.0));
        }
        for placement in [Placement::Floating, Placement::Bottom, Placement::Top] {
            assert_eq!(placement.stand(Toolbar::Gone), (placement, 0.0));
        }
    }

    #[test]
    fn an_attached_island_draws_in_its_fillets_then_rounds_off_as_it_leaves() {
        let bottom = Placement::Bottom;
        assert_eq!(bottom.fillet(40.0, 0.0), FILLET);
        assert_eq!(bottom.corners(20.0, FILLET)[2], 0.0);
        assert_eq!(bottom.fillet(40.0, FILLET), 0.0);
        assert_eq!(
            bottom.corners(20.0, bottom.lift(Toolbar::Bar)),
            Placement::Floating.corners(20.0, 0.0),
            "a capsule once it is up"
        );
        assert_eq!(Placement::Top.fillet(40.0, 0.0), FILLET);
    }
}
