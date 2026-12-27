//! Original FYLER glyphs for Anchor, and folder-only fallback art.
//! The coordinates are a 16-unit icon view box rather than UI spacing;
//! the GPUI renderer supplies the stroke width and palette color.
use fyler_core::editor::AnchorLocation;

pub(crate) type Outline = &'static [&'static [(f32, f32)]];

pub(crate) fn anchor(location: AnchorLocation) -> Outline {
    match location {
        // A small fixed disk, with its status light in the lower strip.
        AnchorLocation::System => &[
            &[
                (2., 7.),
                (4.5, 3.),
                (11.5, 3.),
                (14., 7.),
                (14., 12.5),
                (2., 12.5),
                (2., 7.),
                (14., 7.),
            ],
            &[(4.5, 10.), (6., 10.)],
        ],
        AnchorLocation::Profile => &[
            &[
                (8., 2.),
                (10., 2.8),
                (10.8, 4.8),
                (10., 6.8),
                (8., 7.6),
                (6., 6.8),
                (5.2, 4.8),
                (6., 2.8),
                (8., 2.),
            ],
            &[
                (2.5, 14.),
                (3., 11.5),
                (5., 9.8),
                (8., 9.),
                (11., 9.8),
                (13., 11.5),
                (13.5, 14.),
            ],
        ],
        AnchorLocation::Desktop => &[
            &[(2., 3.), (14., 3.), (14., 10.5), (2., 10.5), (2., 3.)],
            &[(8., 10.5), (8., 13.5)],
            &[(5., 13.5), (11., 13.5)],
        ],
        AnchorLocation::Downloads => &[
            &[(8., 2.), (8., 10.)],
            &[(4.7, 6.7), (8., 10.), (11.3, 6.7)],
            &[(2.5, 10.), (2.5, 13.5), (13.5, 13.5), (13.5, 10.)],
        ],
        AnchorLocation::Documents => &[
            &[
                (4., 2.),
                (9.5, 2.),
                (12.5, 5.),
                (12.5, 14.),
                (4., 14.),
                (4., 2.),
            ],
            &[(9.5, 2.), (9.5, 5.), (12.5, 5.)],
            &[(6., 8.), (10.5, 8.)],
            &[(6., 10.7), (10.5, 10.7)],
        ],
        AnchorLocation::Pictures => &[
            &[(2., 3.), (14., 3.), (14., 13.), (2., 13.), (2., 3.)],
            &[(2., 11.), (5.5, 7.5), (9., 11.), (11., 9.), (14., 12.)],
            &[(10.5, 5.), (11.5, 5.5), (10.5, 6.), (9.5, 5.5), (10.5, 5.)],
        ],
        // Single cloud silhouette, deliberately not the OneDrive brand mark.
        AnchorLocation::OneDrive => &[&[
            (4.2, 12.5),
            (2.4, 11.5),
            (1.7, 9.8),
            (2.2, 8.),
            (3.6, 7.),
            (4.8, 6.9),
            (5.6, 4.7),
            (7.3, 3.5),
            (9.5, 3.5),
            (11.3, 4.8),
            (12., 7.),
            (13.5, 7.6),
            (14.3, 9.3),
            (13.7, 11.4),
            (12., 12.5),
            (4.2, 12.5),
        ]],
        // A terminal prompt rather than a distribution-specific mascot.
        AnchorLocation::Wsl => &[
            &[(2., 3.), (14., 3.), (14., 13.), (2., 13.), (2., 3.)],
            &[(4.2, 5.8), (7., 8.), (4.2, 10.2)],
            &[(8.5, 10.2), (11.8, 10.2)],
        ],
        AnchorLocation::RecycleBin => &[
            &[(2.5, 4.5), (13.5, 4.5)],
            &[(6., 4.5), (6., 2.3), (10., 2.3), (10., 4.5)],
            &[(4., 4.5), (4.8, 13.8), (11.2, 13.8), (12., 4.5)],
            &[(7., 7.), (7., 11.2)],
            &[(9., 7.), (9., 11.2)],
        ],
    }
}

/// Unlike a generic rectangle, the fallback communicates folding state
/// even before the asynchronous Shell icon arrives.
pub(crate) fn folder(expanded: bool) -> Outline {
    if expanded {
        &[
            &[
                (2., 12.8),
                (2., 3.2),
                (6.4, 3.2),
                (7.7, 5.),
                (12.3, 5.),
                (12.3, 7.),
            ],
            &[(2., 12.8), (4.5, 7.), (14.5, 7.), (12., 12.8), (2., 12.8)],
        ]
    } else {
        &[&[
            (2., 3.2),
            (6.4, 3.2),
            (7.7, 5.),
            (14., 5.),
            (14., 12.8),
            (2., 12.8),
            (2., 3.2),
        ]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_anchor_locations_have_distinct_bounded_art() {
        let glyphs = AnchorLocation::ALL.map(anchor);
        for (i, shape) in glyphs.iter().enumerate() {
            assert!(!shape.is_empty());
            assert!(!glyphs[..i].contains(shape));
            assert!(shape.iter().all(|stroke| {
                stroke.len() >= 2
                    && stroke
                        .iter()
                        .all(|&(x, y)| (1.5..=14.5).contains(&x) && (1.5..=14.5).contains(&y))
            }));
        }
    }

    #[test]
    fn expanded_fallback_has_an_open_flap() {
        assert_ne!(folder(true), folder(false));
        assert_eq!(folder(true).len(), 2);
        for shape in [folder(true), folder(false)] {
            assert!(shape.iter().all(|stroke| {
                stroke.len() >= 2
                    && stroke
                        .iter()
                        .all(|&(x, y)| (1.5..=14.5).contains(&x) && (1.5..=14.5).contains(&y))
            }));
        }
    }
}
