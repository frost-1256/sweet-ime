//! Score a noun using its particle and the following predicate stem.
//! Resolve the cue once per start position, before collapsing homophones.
#[derive(Clone, Copy)]
pub(in crate::converter) struct Cue {
    reading: &'static str,
    surface: &'static str,
    bonus: i32,
}

impl Cue {
    #[inline]
    pub(super) const fn new(reading: &'static str, surface: &'static str, bonus: i32) -> Self {
        Self {
            reading,
            surface,
            bonus,
        }
    }

    #[inline]
    pub(in crate::converter) fn bonus(self, len: usize, surface: &[u8]) -> i32 {
        if len != self.reading.len() || surface != self.surface.as_bytes() {
            return 0;
        }
        self.bonus
    }
}

pub(in crate::converter) fn cue(before: &str, rest: &str) -> Option<Cue> {
    if !crate::engine_v2::enabled() {
        return None;
    }
    super::collocations::lookup_right_frame(rest)
        .or_else(|| super::collocations::lookup_left_frame(before, rest))
}

#[cfg(test)]
mod tests {
    #[test]
    fn collocations_are_specific_to_the_noun() {
        for (text, noun) in [
            ("いしをひろう", "石"),
            ("いしをつたえた", "意思"),
            ("きかいをのがす", "機会"),
            ("きかいをなおした", "機械"),
            ("こうぎをもうしこむ", "抗議"),
            ("こうぎのこえ", "抗議"),
            ("かいとうをおくる", "回答"),
            ("かいとうようし", "解答"),
            ("きしゃかいけん", "記者"),
            ("きしゃのごはってん", "貴社"),
            ("きしゃにしつもん", "記者"),
        ] {
            let cue = super::super::collocations::lookup_right_frame(text).unwrap();
            assert!(cue.bonus(cue.reading.len(), noun.as_bytes()) > 0);
            assert_eq!(cue.bonus(text.len(), noun.as_bytes()), 0);
        }
        for text in [
            "いしを",
            "かみを",
            "あめがふる",
            "びんにいれる",
            "きしゃにいく",
        ] {
            assert!(super::super::collocations::lookup_right_frame(text).is_none());
        }
    }

    #[test]
    fn left_frames_do_not_shadow_longer_readings() {
        let rules = super::super::collocations::LEFT_FRAMES;
        for (i, earlier) in rules.iter().enumerate() {
            for later in &rules[i + 1..] {
                let overlapping_prefix = earlier
                    .prev_suffixes
                    .iter()
                    .any(|p| later.prev_suffixes.contains(p));
                if overlapping_prefix && earlier.reading.len() < later.reading.len() {
                    assert!(
                        !later.reading.starts_with(earlier.reading),
                        "LEFT_FRAMES rule {:?} shadows {:?}",
                        earlier.reading,
                        later.reading
                    );
                }
            }
        }
        assert_eq!(
            super::cue("ねつ", "はかったら")
                .unwrap()
                .bonus("はかっ".len(), "測っ".as_bytes()),
            2400
        );
    }
}
