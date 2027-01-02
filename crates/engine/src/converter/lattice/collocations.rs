//! Declarative collocation frame rules and right-context lookahead windows.
//!
//! Keeping every right-context lookahead bound and bidirectional
//! noun–particle–predicate frame in one declarative table allows
//! [`MAX_AFTER_LOOKAHEAD`] to be computed at compile time so the incremental
//! lattice cache cannot silently underestimate a rule's lookahead distance.

use super::frames::Cue;

/// Maximum byte lookahead for `ka_suffix_penalty` (`か` + `のように/のような/のようで`).
pub(super) const KA_SUFFIX_LOOKAHEAD: usize = 15;
/// Maximum byte lookahead for `starts_with_nimodo` (`にもど`).
pub(super) const NIMODO_LOOKAHEAD: usize = 9;

#[derive(Clone, Copy)]
pub(super) struct AfterWindow {
    pub first_char: char,
    pub prefix: &'static str,
    pub max_bytes: usize,
}

/// Every right-context-sensitive rule in `context.rs`, audited so `max_bytes`
/// covers `reading.len() + max_after_match_len`.
pub(super) const AFTER_WINDOWS: &[AfterWindow] = &[
    // `あらい` (9B) + `ながらも` (12B) = 21B.
    AfterWindow {
        first_char: 'あ',
        prefix: "あらい",
        max_bytes: 21,
    },
    AfterWindow {
        first_char: 'い',
        prefix: "いか",
        max_bytes: 15,
    },
    // `いち` (6B) + `をちょうせい` (18B) = 24B.
    AfterWindow {
        first_char: 'い',
        prefix: "いち",
        max_bytes: 24,
    },
    AfterWindow {
        first_char: 'い',
        prefix: "いじ",
        max_bytes: 27,
    },
    AfterWindow {
        first_char: 'し',
        prefix: "しん",
        max_bytes: 21,
    },
    AfterWindow {
        first_char: 'し',
        prefix: "しよ",
        max_bytes: 24,
    },
    AfterWindow {
        first_char: 'し',
        prefix: "しゅ",
        max_bytes: 27,
    },
    // `しちょう` (12B) + `はきしゃかいけん` (24B) = 36B.
    AfterWindow {
        first_char: 'し',
        prefix: "しち",
        max_bytes: 36,
    },
    AfterWindow {
        first_char: 'し',
        prefix: "しは",
        max_bytes: 21,
    },
    AfterWindow {
        first_char: 'し',
        prefix: "しの",
        max_bytes: 21,
    },
    AfterWindow {
        first_char: 'け',
        prefix: "けん",
        max_bytes: 24,
    },
    AfterWindow {
        first_char: 'も',
        prefix: "もと",
        max_bytes: 15,
    },
    // `かい` (6B) + `たい` (6B) = 12B.
    AfterWindow {
        first_char: 'か',
        prefix: "かい",
        max_bytes: 12,
    },
    AfterWindow {
        first_char: 'か',
        prefix: "かみ",
        max_bytes: 18,
    },
    // `かぜ` (6B) + `ちゃんとなお` (18B) = 24B.
    AfterWindow {
        first_char: 'か',
        prefix: "かぜ",
        max_bytes: 24,
    },
    AfterWindow {
        first_char: 'か',
        prefix: "かん",
        max_bytes: 30,
    },
    AfterWindow {
        first_char: 'や',
        prefix: "やま",
        max_bytes: 9,
    },
    AfterWindow {
        first_char: 'ね',
        prefix: "ねん",
        max_bytes: 15,
    },
    AfterWindow {
        first_char: 'く',
        prefix: "くる",
        max_bytes: 12,
    },
    AfterWindow {
        first_char: 'く',
        prefix: "くるま",
        max_bytes: 15,
    },
    // `らいき` (9B) + `のもくひょう` / `のぎょうせき` (18B) = 27B.
    AfterWindow {
        first_char: 'ら',
        prefix: "らい",
        max_bytes: 27,
    },
    AfterWindow {
        first_char: 'つ',
        prefix: "つく",
        max_bytes: 10,
    },
    AfterWindow {
        first_char: 'た',
        prefix: "たち",
        max_bytes: 12,
    },
    AfterWindow {
        first_char: 'た',
        prefix: "たな",
        max_bytes: 12,
    },
    AfterWindow {
        first_char: 'は',
        prefix: "はし",
        max_bytes: 18,
    },
    AfterWindow {
        first_char: 'は',
        prefix: "はや",
        max_bytes: 15,
    },
    AfterWindow {
        first_char: 'き',
        prefix: "きか",
        max_bytes: 27,
    },
    AfterWindow {
        first_char: 'き',
        prefix: "きじ",
        max_bytes: 18,
    },
    AfterWindow {
        first_char: 'き',
        prefix: "きの",
        max_bytes: 24,
    },
    AfterWindow {
        first_char: 'き',
        prefix: "きょ",
        max_bytes: 30,
    },
    AfterWindow {
        first_char: 'こ',
        prefix: "こう",
        max_bytes: 30,
    },
    AfterWindow {
        first_char: 'じ',
        prefix: "じむ",
        max_bytes: 18,
    },
    AfterWindow {
        first_char: 'じ',
        prefix: "じし",
        max_bytes: 24,
    },
    // `じゃっかん` (15B) + age lookahead (24B) = 39B.
    AfterWindow {
        first_char: 'じ',
        prefix: "じゃ",
        max_bytes: 39,
    },
    AfterWindow {
        first_char: 'じ',
        prefix: "じを",
        max_bytes: 12,
    },
    AfterWindow {
        first_char: 'ほ',
        prefix: "ほう",
        max_bytes: 27,
    },
    AfterWindow {
        first_char: 'せ',
        prefix: "せいど",
        max_bytes: 27,
    },
    AfterWindow {
        first_char: 'せ',
        prefix: "せいさ",
        max_bytes: 18,
    },
];

/// Declarative right-context collocation frame: when `rest` starts with
/// `noun_reading + particle + pred` for any `pred` in `pred_prefixes`, boost
/// `(noun_reading -> noun_surface)` by `bonus`.
#[derive(Clone, Copy)]
pub(super) struct RightFrameRule {
    pub noun_reading: &'static str,
    pub noun_surface: &'static str,
    pub particle: &'static str,
    pub pred_prefixes: &'static [&'static str],
    pub bonus: i32,
}

/// Declarative left-context predicate/verb frame: when `before` ends with any
/// suffix in `prev_suffixes` and `rest` starts with `reading`, boost
/// `(reading -> surface)` by `bonus`.
#[derive(Clone, Copy)]
pub(super) struct LeftFrameRule {
    pub prev_suffixes: &'static [&'static str],
    pub reading: &'static str,
    pub surface: &'static str,
    pub bonus: i32,
}

pub(super) const RIGHT_FRAMES: &[RightFrameRule] = &[
    // Existing frames from `frames.rs`.
    RightFrameRule {
        noun_reading: "いし",
        noun_surface: "意思",
        particle: "を",
        pred_prefixes: &["つたえ", "しめす", "ひょうじ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "いし",
        noun_surface: "石",
        particle: "を",
        pred_prefixes: &["ひろ", "なげ", "つむ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "いえ",
        noun_surface: "家",
        particle: "を",
        pred_prefixes: &["で", "たて"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かみ",
        noun_surface: "紙",
        particle: "を",
        pred_prefixes: &["やぶ", "おる", "おっ", "まるめ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かみ",
        noun_surface: "髪",
        particle: "を",
        pred_prefixes: &["とか", "むす", "かわか"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "びん",
        noun_surface: "瓶",
        particle: "を",
        pred_prefixes: &["あけ", "わ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "ひ",
        noun_surface: "日",
        particle: "に",
        pred_prefixes: &["あて", "あた"],
        bonus: 2000,
    },
    RightFrameRule {
        noun_reading: "びん",
        noun_surface: "便",
        particle: "に",
        pred_prefixes: &["の"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "びん",
        noun_surface: "便",
        particle: "を",
        pred_prefixes: &["よやく"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "汽車",
        particle: "に",
        pred_prefixes: &["の"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "汽車",
        particle: "を",
        pred_prefixes: &["おり"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きかい",
        noun_surface: "機械",
        particle: "を",
        pred_prefixes: &["うごか", "そうさ", "なお"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きかい",
        noun_surface: "機会",
        particle: "を",
        pred_prefixes: &["のが", "うしな"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "あめ",
        noun_surface: "飴",
        particle: "を",
        pred_prefixes: &["なめ", "しゃぶ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "こうぎ",
        noun_surface: "講義",
        particle: "を",
        pred_prefixes: &["うけ", "きく"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "こうぎ",
        noun_surface: "抗議",
        particle: "を",
        pred_prefixes: &["もうしこ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "こうぎ",
        noun_surface: "抗議",
        particle: "",
        pred_prefixes: &["のこえ", "かつどう"],
        bonus: 2400,
    },
    // Additional unambiguous homophone disambiguation frames.
    RightFrameRule {
        noun_reading: "かいとう",
        noun_surface: "回答",
        particle: "を",
        pred_prefixes: &["え", "ま", "おく"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かいとう",
        noun_surface: "回答",
        particle: "",
        pred_prefixes: &["きげん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かいとう",
        noun_surface: "解答",
        particle: "",
        pred_prefixes: &["ようし", "らん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かいとう",
        noun_surface: "解答",
        particle: "を",
        pred_prefixes: &["きにゅう"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "記者",
        particle: "が",
        pred_prefixes: &["しゅざい"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "記者",
        particle: "に",
        pred_prefixes: &["しつもん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "記者",
        particle: "",
        pred_prefixes: &["かいけん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "貴社",
        particle: "の",
        pred_prefixes: &["ごはってん", "せいひん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "きしゃ",
        noun_surface: "貴社",
        particle: "を",
        pred_prefixes: &["しぼう"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "じゅしん",
        noun_surface: "受信",
        particle: "",
        pred_prefixes: &["とれい", "ぼっくす"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かんしん",
        noun_surface: "関心",
        particle: "を",
        pred_prefixes: &["も", "よせ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "かんしん",
        noun_surface: "関心",
        particle: "が",
        pred_prefixes: &["たか", "あっ", "ない"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "ほしょう",
        noun_surface: "保証",
        particle: "",
        pred_prefixes: &["きかん", "しょ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "ほしょう",
        noun_surface: "保障",
        particle: "",
        pred_prefixes: &["せいど", "あんぜん"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "こうしん",
        noun_surface: "更新",
        particle: "",
        pred_prefixes: &["りれき", "てつづき"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "こうしん",
        noun_surface: "行進",
        particle: "",
        pred_prefixes: &["きょく"],
        bonus: 2400,
    },
    // Colloquial and standard measurement / incident / military-civic frames.
    RightFrameRule {
        noun_reading: "ねつ",
        noun_surface: "熱",
        particle: "",
        pred_prefixes: &["はかっ", "はかる", "はかれ"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "ねつ",
        noun_surface: "熱",
        particle: "を",
        pred_prefixes: &["はかっ", "はかる", "はかれ", "だす", "だし"],
        bonus: 2400,
    },
    RightFrameRule {
        noun_reading: "はち",
        noun_surface: "蜂",
        particle: "が",
        pred_prefixes: &["すを", "とぶ", "とん", "さす", "さし", "ささ"],
        bonus: 2800,
    },
    RightFrameRule {
        noun_reading: "じゅうしょう",
        noun_surface: "重傷",
        particle: "を",
        pred_prefixes: &["おう", "おい", "おっ", "おわ"],
        bonus: 2600,
    },
    RightFrameRule {
        noun_reading: "こうてい",
        noun_surface: "校庭",
        particle: "を",
        pred_prefixes: &["こうしん", "はし"],
        bonus: 2600,
    },
];

pub(super) const LEFT_FRAMES: &[LeftFrameRule] = &[
    LeftFrameRule {
        prev_suffixes: &[
            "いえを",
            "家を",
            "びるを",
            "ビルを",
            "じゅうたくを",
            "住宅を",
            "がっこうを",
            "学校を",
        ],
        reading: "たてる",
        surface: "建てる",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "いしを",
            "石を",
            "ごみを",
            "ゴミを",
            "さいふを",
            "財布を",
            "かぎを",
            "鍵を",
        ],
        reading: "ひろう",
        surface: "拾う",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["かみを", "髪を"],
        reading: "とかす",
        surface: "梳かす",
        bonus: 3600,
    },
    LeftFrameRule {
        prev_suffixes: &["かみを", "紙を"],
        reading: "おる",
        surface: "折る",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["はしを", "橋を"],
        reading: "かける",
        surface: "架ける",
        bonus: 3600,
    },
    LeftFrameRule {
        prev_suffixes: &["かぜが", "風が"],
        reading: "ふく",
        surface: "吹く",
        bonus: 2400,
    },
    // Additional unambiguous left-context predicate frames.
    LeftFrameRule {
        prev_suffixes: &["びょういんを", "病院を", "ないかを", "内科を"],
        reading: "じゅしん",
        surface: "受診",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["めーるを", "メールを", "でんぱを", "電波を"],
        reading: "じゅしん",
        surface: "受信",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["れいとうを", "冷凍を", "ふぁいるを", "ファイルを"],
        reading: "かいとう",
        surface: "解凍",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["そんがいを", "損害を"],
        reading: "ほしょう",
        surface: "補償",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["せきにんを", "責任を"],
        reading: "ついきゅう",
        surface: "追及",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["げんいんを", "原因を", "しんりを", "真理を"],
        reading: "ついきゅう",
        surface: "追究",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["ねつ", "熱", "ねつを", "熱を", "たいおんを", "体温を"],
        reading: "はかり",
        surface: "測り",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["ねつ", "熱", "ねつを", "熱を", "たいおんを", "体温を"],
        reading: "はかっ",
        surface: "測っ",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &["ねつ", "熱", "ねつを", "熱を", "たいおんを", "体温を"],
        reading: "はかる",
        surface: "測る",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "はちが",
            "蜂が",
            "とりが",
            "鳥が",
            "つばめが",
            "ツバメが",
            "からすが",
            "カラスが",
            "ありが",
            "蟻が",
            "くもが",
            "蜘蛛が",
        ],
        reading: "す",
        surface: "巣",
        bonus: 2600,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "じゅうしょうを",
            "重傷を",
            "けがを",
            "怪我を",
            "きずを",
            "傷を",
            "ふしょうを",
            "負傷を",
        ],
        reading: "おう",
        surface: "負う",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "じゅうしょうを",
            "重傷を",
            "けがを",
            "怪我を",
            "きずを",
            "傷を",
            "ふしょうを",
            "負傷を",
        ],
        reading: "おい",
        surface: "負い",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "じゅうしょうを",
            "重傷を",
            "けがを",
            "怪我を",
            "きずを",
            "傷を",
            "ふしょうを",
            "負傷を",
        ],
        reading: "おっ",
        surface: "負っ",
        bonus: 2400,
    },
    LeftFrameRule {
        prev_suffixes: &[
            "こうていを",
            "校庭を",
            "こうていで",
            "校庭で",
            "ぱれーどを",
            "パレードを",
        ],
        reading: "こうしん",
        surface: "行進",
        bonus: 2600,
    },
];

const fn max_usize(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

const fn compute_right_frame_max_bytes() -> usize {
    let mut m = 0usize;
    let mut i = 0usize;
    while i < RIGHT_FRAMES.len() {
        let r = RIGHT_FRAMES[i];
        let base = r.noun_reading.len() + r.particle.len();
        let mut j = 0usize;
        while j < r.pred_prefixes.len() {
            m = max_usize(m, base + r.pred_prefixes[j].len());
            j += 1;
        }
        i += 1;
    }
    m
}

const fn compute_max_after_lookahead() -> usize {
    let mut m = max_usize(KA_SUFFIX_LOOKAHEAD, NIMODO_LOOKAHEAD);
    m = max_usize(m, compute_right_frame_max_bytes());
    let mut i = 0usize;
    while i < AFTER_WINDOWS.len() {
        m = max_usize(m, AFTER_WINDOWS[i].max_bytes);
        i += 1;
    }
    m
}

/// Compile-time maximum right-context lookahead in bytes across all frame and
/// collocation rules.
pub(super) const MAX_AFTER_LOOKAHEAD: usize = compute_max_after_lookahead();
pub(super) const RIGHT_FRAME_WINDOW: usize = compute_right_frame_max_bytes();

/// Exact byte length of `rule`'s longest right-context match.
#[inline]
fn rule_max_bytes(r: &RightFrameRule) -> usize {
    let base = r.noun_reading.len() + r.particle.len();
    r.pred_prefixes
        .iter()
        .map(|p| base + p.len())
        .max()
        .unwrap_or(base)
}

/// Looks up a matching declarative right-context frame cue at the start of `rest`.
#[inline]
pub(super) fn lookup_right_frame(rest: &str) -> Option<Cue> {
    let first = rest.chars().next()?;
    for rule in RIGHT_FRAMES {
        if !rule.noun_reading.starts_with(first) {
            continue;
        }
        let Some(after_noun) = rest.strip_prefix(rule.noun_reading) else {
            continue;
        };
        let Some(tail) = after_noun.strip_prefix(rule.particle) else {
            continue;
        };
        if rule.pred_prefixes.iter().any(|p| tail.starts_with(p)) {
            return Some(Cue::new(rule.noun_reading, rule.noun_surface, rule.bonus));
        }
    }
    None
}

/// Looks up a matching declarative left-context predicate frame cue.
#[inline]
pub(super) fn lookup_left_frame(before: &str, rest: &str) -> Option<Cue> {
    let last_char = before.chars().next_back()?;
    let first_rest = rest.chars().next()?;
    for rule in LEFT_FRAMES {
        if !rule.reading.starts_with(first_rest) {
            continue;
        }
        if !rest.starts_with(rule.reading) {
            continue;
        }
        if rule
            .prev_suffixes
            .iter()
            .any(|s| s.ends_with(last_char) && before.ends_with(s))
        {
            return Some(Cue::new(rule.reading, rule.surface, rule.bonus));
        }
    }
    None
}

/// True if a node starting at `rest` can inspect characters crossing `rem`
/// bytes past its start (either via a right-context frame rule or an
/// `AFTER_WINDOWS` rule).
#[inline]
pub(super) fn is_after_sensitive(rest: &str, rem: usize) -> bool {
    let Some(c) = rest.chars().next() else {
        return false;
    };
    if rem <= RIGHT_FRAME_WINDOW {
        for rule in RIGHT_FRAMES {
            if !rule.noun_reading.starts_with(c) {
                continue;
            }
            if rem <= rule_max_bytes(rule)
                && (rest.starts_with(rule.noun_reading) || rule.noun_reading.starts_with(rest))
            {
                return true;
            }
        }
    }
    for w in AFTER_WINDOWS {
        if w.first_char == c
            && rem <= w.max_bytes
            && (rest.starts_with(w.prefix) || w.prefix.starts_with(rest))
        {
            return true;
        }
    }
    false
}
