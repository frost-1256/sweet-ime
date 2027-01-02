//! Context bonuses for homophones that the surrounding text decides.

/// Text on the current line before the composition. Newlines start a new
/// paragraph/line, so text before the last line break does not continue into
/// the current reading.
pub(in crate::converter) fn active_context_line(left_context: &str) -> &str {
    left_context.rsplit(['\n', '\r']).next().unwrap_or("")
}

/// True when `after` (within `incremental.rs`'s 24-byte lookahead window for
/// `じゃっかん`) starts with a Japanese age expression such as `はたち`,
/// `18さい`, `にじゅうさい`, or `じゅうはっさい`.
fn is_age_after_jakkan(after: &str) -> bool {
    let mut end = after.len().min(24);
    while end > 0 && !after.is_char_boundary(end) {
        end -= 1;
    }
    let head = &after[..end];
    if head.starts_with("はたち") {
        return true;
    }
    let is_digit = |ch: char| ch.is_ascii_digit() || ('０'..='９').contains(&ch);
    let after_digits = head.trim_start_matches(is_digit);
    if after_digits.len() != head.len() {
        return after_digits.starts_with("さい");
    }
    let mut rest = head;
    let mut has_num = false;
    for tens_digit in ["に", "さん", "よん", "ご", "ろく", "なな", "はち", "きゅう"]
    {
        if let Some(after_digit) = rest.strip_prefix(tens_digit) {
            if let Some(after_ten) = after_digit
                .strip_prefix("じゅう")
                .or_else(|| after_digit.strip_prefix("じゅっ"))
                .or_else(|| after_digit.strip_prefix("じっ"))
            {
                rest = after_ten;
                has_num = true;
                if after_digit.starts_with("じゅっ") || after_digit.starts_with("じっ") {
                    return rest.starts_with("さい");
                }
            }
            break;
        }
    }
    if !has_num {
        if let Some(after_ten) = rest.strip_prefix("じゅう") {
            rest = after_ten;
            has_num = true;
        } else if let Some(after_ten) = rest
            .strip_prefix("じゅっ")
            .or_else(|| rest.strip_prefix("じっ"))
        {
            return after_ten.starts_with("さい");
        }
    }
    for ones in [
        "いっ",
        "いち",
        "に",
        "さん",
        "よん",
        "ご",
        "ろっ",
        "ろく",
        "なな",
        "しち",
        "はっ",
        "はち",
        "きゅう",
    ] {
        if let Some(after_one) = rest.strip_prefix(ones) {
            rest = after_one;
            has_num = true;
            break;
        }
    }
    has_num && rest.starts_with("さい")
}

/// Prefer common homophones where the surrounding reading or committed left
/// context already supplies unambiguous collocation context.
pub(super) fn context_bonus(
    left_context: &str,
    before: &str,
    reading: &str,
    after: &str,
    surface: &str,
) -> i32 {
    let line = active_context_line(left_context);
    let ctx = if before.is_empty() { line } else { "" };
    // Tail of the current sentence on `line`, capped to ~60 bytes at a char
    // boundary, so cross-commit `prev_contains` keeps working after the user
    // types leading words in the same sentence without crossing sentence breaks.
    let line_sentence_tail = {
        let after_break = line
            .rsplit(['。', '．', '！', '？', '!', '?'])
            .next()
            .unwrap_or("");
        if after_break.len() <= 60 {
            after_break
        } else {
            let mut start = after_break.len() - 60;
            while start < after_break.len() && !after_break.is_char_boundary(start) {
                start += 1;
            }
            &after_break[start..]
        }
    };
    let before_has_sentence_break = before.contains(['。', '．', '！', '？', '!', '?']);
    let spans_seam = |pattern: &str| {
        if pattern.is_empty() || line_sentence_tail.is_empty() || before.is_empty() {
            return false;
        }
        pattern.char_indices().skip(1).any(|(idx, _)| {
            line_sentence_tail.ends_with(&pattern[..idx]) && before.starts_with(&pattern[idx..])
        })
    };
    let prev_ends = |kana: &str, committed: &str| {
        // A particle or a longer suffix can be typed after committing the
        // noun. Match across that seam without allocating a joined string.
        before.ends_with(kana)
            || (!line.is_empty()
                && [kana, committed].into_iter().any(|pattern| {
                    pattern
                        .strip_suffix(before)
                        .is_some_and(|prefix| !prefix.is_empty() && line.ends_with(prefix))
                }))
    };
    let prev_contains = |kana: &str, committed: &str| {
        if before.contains(kana) {
            return true;
        }
        if before.is_empty() {
            return !ctx.is_empty()
                && (ctx.contains(kana) || (!committed.is_empty() && ctx.contains(committed)));
        }
        !before_has_sentence_break
            && !line_sentence_tail.is_empty()
            && (line_sentence_tail.contains(kana)
                || (!committed.is_empty() && line_sentence_tail.contains(committed))
                || spans_seam(kana)
                || (!committed.is_empty() && spans_seam(committed)))
    };
    let is_digit = |ch: char| ch.is_ascii_digit() || ('０'..='９').contains(&ch);
    // Dispatch on the first character so unrelated homophones skip the
    // remaining surface and context checks.
    let Some(first) = surface.chars().next() else {
        return 0;
    };
    match first {
        // Distinguish laundry from making a selection using weather
        // and household context on the current line.
        '洗' if surface == "洗濯"
            && reading == "せんたく"
            && (prev_ends("てんきがいいから", "天気がいいから")
                || prev_ends("てんきがいいので", "天気がいいので")
                || prev_ends("てんきがよいので", "天気が良いので")
                || prev_ends("てんきがよくて", "天気が良くて")
                || prev_ends("はれたので", "晴れたので")
                || prev_ends("ふくを", "服を")
                || prev_ends("ふくは", "服は")
                || prev_ends("たおるを", "タオルを")
                || prev_ends("たおるは", "タオルは")
                || prev_ends("しゃつを", "シャツを")
                || prev_ends("しゃつは", "シャツは")
                || prev_ends("しーつは", "シーツは")
                || prev_ends("にっとは", "ニットは")) =>
        {
            2600
        }
        '山' if surface == "山"
            && reading == "やま"
            && after.starts_with('は')
            && (prev_ends("たかい", "高い")
                || prev_ends("いちの", "一の")
                || prev_ends("のぼった", "登った")
                || prev_ends("ゆきの", "雪の")) =>
        {
            1800
        }
        '代' if surface == "代"
            && reading == "だい"
            && (prev_ends("びよういん", "美容院")
                || prev_ends("びょういん", "病院")
                || prev_ends("くりーにんぐ", "クリーニング")
                || prev_ends("たくしー", "タクシー")
                || prev_ends("がそりん", "ガソリン")
                || prev_ends("でんき", "電気")) =>
        {
            2400
        }
        '方' if surface == "方"
            && reading == "ほう"
            && (prev_ends("こっちの", "")
                || prev_ends("そっちの", "")
                || prev_ends("あっちの", "")
                || prev_ends("どっちの", "")) =>
        {
            1500
        }
        'お' if surface == "お酢"
            && reading == "おす"
            && (prev_ends("さとうと", "砂糖と")
                || prev_ends("しおと", "塩と")
                || prev_ends("しょうゆと", "醤油と")
                || prev_ends("みりんと", "味醂と")) =>
        {
            2800
        }
        '臭' if surface.starts_with("臭っ")
            && reading.starts_with("におっ")
            && (prev_ends("くんくん", "クンクン") || prev_ends("ぷーんと", "プーンと")) =>
        {
            3000
        }
        '念' if surface == "念"
            && reading == "ねん"
            && after.starts_with("のため")
            && (before.is_empty() && ctx.is_empty() || prev_ends("、", "")) =>
        {
            3000
        }
        '立' if surface == "立ち" && reading == "たち" && after.starts_with("きえ") => 2400,
        '棚' if surface == "棚"
            && reading == "たな"
            && after.is_empty()
            && before.is_empty()
            && ctx.is_empty() =>
        {
            1900
        }
        '行' if surface == "行か"
            && reading == "いか"
            && (after.starts_with("なけれ")
                || after.starts_with("なくて")
                || after.starts_with("ないで"))
            && (before.is_empty() && ctx.is_empty()
                || prev_ends("に", "")
                || prev_ends("へ", "")) =>
        {
            1300
        }
        '来' if surface == "来る" && reading == "くる" && after.starts_with("わぁ") => 1500,
        '今' if surface == "今日" && reading == "きょう" && after.starts_with("きゅうりょうび") => {
            1800
        }

        '位' if surface == "位置"
            && reading == "いち"
            && (prev_ends("たいしょうの", "対称の")
                || prev_ends("げんざいの", "現在の")
                || prev_ends("ちゅうしんの", "中心の")
                || after.starts_with("をかくにん")
                || after.starts_with("をちょうせい")) =>
        {
            2200
        }
        '信' if surface == "信任" && reading == "しんにん" && after.starts_with("をえ") => {
            2200
        }
        '見' if surface == "見当" && reading == "けんとう" && after.starts_with("をつけ") => {
            2200
        }
        '性' if surface == "性格"
            && reading == "せいかく"
            && (prev_ends("わがままな", "")
                || prev_ends("おだやかな", "穏やかな")
                || prev_ends("まじめな", "真面目な")
                || prev_ends("やさしい", "優しい")) =>
        {
            1800
        }
        '元' if surface == "元" && reading == "もと" && after.starts_with("にもど") => 1800,
        '円' if surface == "円"
            && reading == "えん"
            && (before.ends_with(is_digit) || (before.is_empty() && ctx.ends_with(is_digit))) =>
        {
            1200
        }
        '降' if reading.starts_with('ふ')
            && (prev_ends("あめが", "雨が") || prev_ends("ゆきが", "雪が")) =>
        {
            1200
        }
        '止' | 'や'
            if (surface.starts_with('止')
                || surface.starts_with("やん")
                || surface.starts_with("やむ"))
                && reading.starts_with('や')
                && (prev_ends("あめが", "雨が")
                    || prev_ends("ゆきが", "雪が")
                    || prev_ends("かぜが", "風が")) =>
        {
            1200
        }
        '書' if reading.starts_with('か')
            && (prev_ends("てがみを", "手紙を")
                || prev_ends("なまえを", "名前を")
                || prev_ends("きじを", "記事を")
                || prev_ends("ぶんしょうを", "文章を")
                || prev_ends("こたえを", "答えを")
                || ((prev_contains("こくばんに", "黒板に")
                    || prev_contains("のーとに", "ノートに")
                    || prev_contains("ほわいとぼーどに", "ホワイトボードに"))
                    && prev_ends("を", "を")
                    && !prev_ends("えを", "絵を")
                    && !prev_ends("いらすとを", "イラストを")
                    && !prev_ends("ずを", "図を"))) =>
        {
            2000
        }
        '描' if reading.starts_with('か')
            && (before == "えを"
                || prev_ends("絵を", "絵を")
                || prev_ends("まんがを", "漫画を")
                || prev_ends("いらすとを", "イラストを")
                || prev_ends("にがおえを", "似顔絵を")
                || (prev_ends("ずを", "図を")
                    && !prev_ends("きずを", "傷を")
                    && !prev_ends("みずを", "水を"))) =>
        {
            2600
        }
        '録' if reading.starts_with('と')
            && (prev_ends("おんせいを", "音声を")
                || prev_ends("ばんぐみを", "番組を")
                || prev_ends("らじおを", "ラジオを")) =>
        {
            3200
        }
        '採' if reading.starts_with('と')
            && (prev_ends("けつえきを", "血液を")
                || prev_ends("けんたいを", "検体を")
                || prev_ends("さんぷるを", "サンプルを")) =>
        {
            2200
        }
        '撮' if reading.starts_with('と')
            && (prev_ends("しゃしんを", "写真を")
                || prev_ends("どうがを", "動画を")
                || prev_ends("えいがを", "映画を")) =>
        {
            1200
        }
        '髪' if surface == "髪"
            && reading == "かみ"
            && (after.starts_with("をき")
                || after.starts_with("がのび")
                || after.starts_with("をあら")
                || after.starts_with("をそめ")
                || after.starts_with("をかわか")) =>
        {
            1200
        }
        '風' if surface == "風邪"
            && reading == "かぜ"
            && (after.starts_with("をひ")
                || after.starts_with("がなお")
                || after.starts_with("をなお")
                || after.starts_with("なおし")
                || after.starts_with("ちゃんとなお")
                || after.starts_with("はやくなお")
                || after.starts_with("ひい")
                || after.starts_with("ひか")
                || after.starts_with("ぐすり")
                || after.starts_with("っぽ")) =>
        {
            1800
        }
        '空' if (reading.starts_with("あい")
            || reading.starts_with("あく")
            || reading.starts_with("あき"))
            && (prev_ends("よていが", "予定が")
                || prev_ends("じかんが", "時間が")
                || prev_ends("せきが", "席が")
                || prev_ends("へやが", "部屋が")
                || prev_ends("てが", "手が")
                || prev_ends("おなかが", "お腹が")
                || prev_ends("すけじゅーるが", "スケジュールが")) =>
        {
            2000
        }
        '治' if reading.starts_with("なお")
            && (prev_contains("かぜ", "風邪")
                || prev_contains("びょうき", "病気")
                || prev_contains("けが", "怪我")
                || prev_contains("きず", "傷")
                || prev_contains("びょういん", "病院")
                || prev_contains("くすり", "薬")
                || prev_ends("ねつが", "熱が")
                || prev_ends("いたみが", "痛みが")) =>
        {
            1800
        }
        '沿' if reading.starts_with("そ")
            && (prev_ends("ようぼうに", "要望に")
                || prev_ends("ほうしんに", "方針に")
                || prev_ends("いこうに", "意向に")
                || prev_ends("きたいに", "期待に")
                || prev_ends("しゅしに", "趣旨に")
                || prev_ends("けいかくに", "計画に")
                || prev_ends("もくてきに", "目的に")
                || prev_ends("るーるに", "ルールに")
                || prev_ends("がいどらいんに", "ガイドラインに")
                || prev_ends("きじゅんに", "基準に")
                || prev_ends("きぼうに", "希望に")
                || prev_ends("かわに", "川に")
                || prev_ends("みちに", "道に")) =>
        {
            2200
        }
        '診' if reading.starts_with("み")
            && (prev_ends("びょういんで", "病院で")
                || prev_ends("いしゃに", "医者に")
                || prev_ends("おいしゃさんに", "お医者さんに")
                || prev_ends("いしに", "医師に")
                || prev_ends("ないかで", "内科で")
                || prev_ends("げかで", "外科で")
                || prev_ends("がんかで", "眼科で")
                || prev_ends("ひふかで", "皮膚科で")
                || prev_ends("しかで", "歯科で")
                || prev_ends("はいしゃで", "歯医者で")
                || prev_ends("くりにっくで", "クリニックで")
                || prev_ends("しんりょうじょで", "診療所で")) =>
        {
            2200
        }
        '厚' if (reading.starts_with("あつい") || reading.starts_with("あつく"))
            && (prev_ends("きじが", "生地が")
                || prev_ends("きじは", "生地は")
                || prev_ends("ほんが", "本が")
                || prev_ends("ほんは", "本は")
                || prev_ends("かべが", "壁が")
                || prev_ends("くもが", "雲が")
                || prev_ends("かわが", "皮が")
                || prev_ends("こおりが", "氷が")
                || prev_ends("そうが", "層が")
                || prev_ends("いたが", "板が")
                || prev_ends("かみが", "紙が")
                || prev_ends("ぬのが", "布が")
                || prev_ends("にくが", "肉が")
                || prev_ends("くちびるが", "唇が")) =>
        {
            2600
        }
        '生' if surface == "生地"
            && reading == "きじ"
            && (after.starts_with("があつ")
                || after.starts_with("がうす")
                || after.starts_with("をこね")
                || prev_contains("ふく", "服")
                || prev_contains("ぬの", "布")
                || prev_contains("ぱん", "パン")
                || prev_contains("ぴざ", "ピザ")) =>
        {
            1800
        }
        '速' if (reading.starts_with("はやい") || reading.starts_with("はやく"))
            && !after.starts_with(['つ', 'で', 'き', 'お'])
            && (prev_contains("よみこみ", "読み込み")
                || prev_contains("かきこみ", "書き込み")
                || prev_contains("しょり", "処理")
                || prev_contains("つうしん", "通信")
                || prev_contains("かいせん", "回線")
                || prev_contains("えれべーたー", "エレベーター")
                || prev_contains("すぴーど", "スピード")
                || prev_contains("そくど", "速度")
                || prev_ends("あしが", "足が")
                || prev_ends("かいてんが", "回転が")
                || prev_ends("はしるのが", "走るのが")
                || prev_ends("ながれが", "流れが")) =>
        {
            1400
        }
        '代' if reading.starts_with("かわ")
            && (prev_ends("しふと", "シフト")
                || prev_ends("しふとを", "シフトを")
                || prev_ends("とうばんを", "当番を")
                || prev_ends("やくわりを", "役割を")
                || prev_ends("ばとんを", "バトンを")
                || prev_ends("うんてんを", "運転を")
                || prev_ends("ばしょを", "場所を")
                || prev_ends("せきを", "席を")) =>
        {
            2800
        }
        '弱' if surface == "弱冠" && reading == "じゃっかん" && is_age_after_jakkan(after) => {
            3800
        }
        '昨' if surface == "昨日"
            && reading == "きのう"
            && before.is_empty()
            && ctx.is_empty()
            && (after.starts_with("から")
                || after.starts_with("まで")
                || after.starts_with("、")
                || after.starts_with("のよる")
                || after.starts_with("のあさ")
                || after.starts_with("のばん")
                || after.starts_with("とうきょう")
                || after.starts_with("おおさか")
                || after.starts_with("きょうと")
                || after.starts_with("がっこう")
                || after.starts_with("かいしゃ")
                || after.starts_with("えき")
                || after.starts_with("びょういん")
                || after.starts_with("かみき")) =>
        {
            1600
        }
        '黄' if surface == "黄身"
            && reading == "きみ"
            && (prev_contains("たまご", "卵") || prev_contains("たまご", "玉子")) =>
        {
            3200
        }
        '市' if surface == "市長"
            && reading == "しちょう"
            && (after.starts_with("はきしゃかいけん")
                || after.starts_with("のかいけん")
                || after.starts_with("せんきょ")
                || after.starts_with("がはっぴょう")
                || after.starts_with("がはつげん")) =>
        {
            1600
        }
        '市' if surface == "市"
            && reading == "し"
            && before.is_empty()
            && ctx.is_empty()
            && (after.starts_with("はじゅうみん")
                || after.starts_with("はしみん")
                || after.starts_with("のじゅうみん")
                || after.starts_with("のしみん")
                || after.starts_with("のじょうれい")) =>
        {
            1600
        }
        '来' if surface == "来期"
            && reading == "らいき"
            && (after.starts_with("のよさん")
                || after.starts_with("のけいかく")
                || after.starts_with("のもくひょう")
                || after.starts_with("のうりあげ")
                || after.starts_with("のぎょうせき")) =>
        {
            1200
        }
        '車' if surface == "車"
            && reading == "くるま"
            && after.starts_with("で")
            && prev_ends("まで", "まで") =>
        {
            1800
        }
        '箸' if surface == "箸"
            && reading == "はし"
            && (after.starts_with("でたべ")
                || after.starts_with("をつか")
                || after.starts_with("をもつ")
                || after.starts_with("をおく")) =>
        {
            1200
        }
        '渡' if reading.starts_with("わた") && prev_ends("はしを", "橋を") => 1200,
        '着' if reading == "つく"
            && prev_ends("もう", "")
            && (after.is_empty() || after.starts_with(['さ', 'よ', 'ね', 'ぞ', '！', '。'])) =>
        {
            2200
        }
        '着' if (reading.starts_with("つく") || reading.starts_with("つい"))
            && (prev_ends("えきに", "駅に")
                || prev_ends("なんじに", "何時に")
                || prev_ends("くうこうに", "空港に")
                || prev_ends("いえに", "家に")
                || prev_ends("ほてるに", "ホテルに")
                || prev_ends("もうすぐ", "")) =>
        {
            1200
        }
        '入' | '淹'
            if reading.starts_with("いれ")
                && (prev_ends("こーひーを", "コーヒーを")
                    || prev_ends("おちゃを", "お茶を")
                    || prev_ends("こうちゃを", "紅茶を")) =>
        {
            1200
        }
        '機' if surface == "機械"
            && reading == "きかい"
            && (after.starts_with("がこしょう")
                || after.starts_with("をしゅうり")
                || after.starts_with("をそうさ")
                || after.starts_with("はでんげん")
                || after.starts_with("のでんげん")
                || after.starts_with("がうごか")
                || after.starts_with("のそうさ")
                || after.starts_with("のしゅうり")) =>
        {
            2600
        }
        '満' if surface == "満車"
            && reading == "まんしゃ"
            && prev_ends("ちゅうしゃじょうが", "駐車場が") =>
        {
            1500
        }
        '口' if surface == "口座"
            && reading == "こうざ"
            && (after.starts_with("をかいせつ")
                || after.starts_with("にふりこ")
                || after.starts_with("からひきお")) =>
        {
            1200
        }
        '開' if surface == "開設"
            && reading == "かいせつ"
            && (prev_ends("こうざを", "口座を")
                || prev_ends("ぎんこうこうざの", "銀行口座の")
                || prev_ends("ふつうこうざの", "普通口座の")) =>
        {
            1200
        }
        '漢' if surface == "漢字"
            && reading == "かんじ"
            && (after.starts_with("へんかん")
                || after.starts_with("のよみ")
                || after.starts_with("をけんさく")
                || after.starts_with("をかく")
                || after.starts_with("をおぼ")
                || after.starts_with("のかきとり")
                || after.starts_with("のべんきょう")
                || after.starts_with("のれんしゅう")
                || after.starts_with("のてすと")
                || prev_contains("ひらがな", "平仮名")
                || prev_contains("かたかな", "カタカナ")
                || prev_contains("ろーまじ", "ローマ字")
                || prev_contains("かなに", "仮名に")
                || prev_contains("かなを", "仮名を")
                || prev_contains("かなと", "仮名と")
                || (prev_ends("にほんごの", "日本語の")
                    && !after.starts_with("がする")
                    && !after.starts_with("がし"))) =>
        {
            2400
        }
        '幹' if surface == "幹事"
            && reading == "かんじ"
            && (prev_ends("ぼうねんかいの", "忘年会の")
                || prev_ends("しんねんかいの", "新年会の")
                || prev_ends("かんそうげいかいの", "歓送迎会の")
                || prev_ends("かんげいかいの", "歓迎会の")
                || prev_ends("そうべつかいの", "送別会の")
                || prev_ends("のみかいの", "飲み会の")
                || prev_ends("どうそうかいの", "同窓会の")
                || prev_ends("にじかいの", "二次会の")
                || prev_ends("ぱーてぃーの", "パーティーの")) =>
        {
            2600
        }
        '欠' if surface == "欠航"
            && reading == "けっこう"
            && (prev_ends("ひこうきが", "飛行機が")
                || prev_ends("ひこうきは", "飛行機は")
                || prev_ends("びんが", "便が")
                || prev_ends("びんは", "便は")
                || prev_ends("ふらいとが", "フライトが")
                || prev_ends("ふぇりーが", "フェリーが")
                || prev_ends("ふねが", "船が")) =>
        {
            2600
        }
        '感' if surface == "感じ"
            && reading == "かんじ"
            && !(prev_contains("ひらがな", "平仮名")
                || prev_contains("かたかな", "カタカナ")
                || prev_contains("ろーまじ", "ローマ字")
                || prev_contains("かなに", "仮名に")
                || prev_contains("かなを", "仮名を")
                || prev_contains("かなと", "仮名と")
                || prev_contains("もじ", "文字"))
            && (prev_ends("いい", "良い")
                || prev_ends("よい", "良い")
                || prev_ends("こんな", "")
                || prev_ends("そんな", "")
                || prev_ends("あんな", "")
                || prev_ends("どんな", "")
                || prev_ends("おなじ", "同じ")
                || prev_ends("へんな", "変な")
                || prev_ends("いやな", "嫌な")
                || prev_ends("すてきな", "素敵な")
                || prev_ends("いう", "言う")
                || prev_ends("みたいな", "")
                || prev_ends("って", "")
                || after.starts_with("がする")
                || after.starts_with("がし")
                || after.starts_with("がいい")
                || after.starts_with("がよい")
                || after.starts_with("がわる")
                || after.starts_with("になる")
                || after.starts_with("になっ")
                || after.starts_with("になり")
                || after.starts_with("にする")
                || after.starts_with("にし")
                || after.starts_with("かも")
                || after.starts_with("かな")
                || after.starts_with("だよね")
                || after.starts_with("なんだ")
                || after.starts_with("だけど")
                || after.starts_with("ですね")
                || after.starts_with("でした")) =>
        {
            1200
        }
        'ジ' if surface == "ジム"
            && reading == "じむ"
            && (after.starts_with("にかよ") || after.starts_with("にいく")) =>
        {
            1200
        }
        '仕' if surface == "仕様"
            && reading == "しよう"
            && (after.starts_with("をきめ")
                || after.starts_with("をかえ")
                || after.starts_with("をへんこう")
                || after.starts_with("しょ")) =>
        {
            1200
        }
        '地' if surface == "地震"
            && reading == "じしん"
            && (after.starts_with("があっ")
                || after.starts_with("がおき")
                || after.starts_with("がくる")
                || after.starts_with("そくほう")) =>
        {
            1200
        }
        // A request to proofread, especially manuscript or copy. Avoid
        // overriding an explicit object such as a system's configuration.
        '校' if surface == "校正"
            && reading == "こうせい"
            && (((before.is_empty() && ctx.is_empty())
                && (after.starts_with("をおねがい")
                    || after.starts_with("をいらい")
                    || after.starts_with("をたの")
                    || after.starts_with("をしてくださ")))
                || ((prev_ends("げんこうの", "原稿の")
                    || prev_ends("ぶんしょうの", "文章の")
                    || prev_ends("きじの", "記事の")
                    || prev_ends("ほんぶんの", "本文の")
                    || prev_ends("どきゅめんとの", "ドキュメントの")
                    || prev_ends("しりょうの", "資料の")
                    || prev_ends("てきすとの", "テキストの"))
                    && (after.starts_with("をおねがい")
                        || after.starts_with("をいらい")
                        || after.starts_with("をたの")
                        || after.starts_with("をしてくださ")
                        || after.starts_with("と")
                        || after.starts_with("が")
                        || after.starts_with("をすま")
                        || after.starts_with("をおえ")))) =>
        {
            3400
        }
        '異' if surface == "異常"
            && reading == "いじょう"
            && !before.ends_with(is_digit)
            && !ctx.ends_with(is_digit)
            && (after.starts_with("がみつ")
                || after.starts_with("がはっせい")
                || after.starts_with("がない")
                || after.starts_with("がある")) =>
        {
            3000
        }
        '法' if reading == "ほうてい"
            && surface == "法廷"
            && (after.starts_with("のはんけつ") || after.starts_with("でしんり")) =>
        {
            1500
        }
        '字' if reading == "じ"
            && surface == "字"
            && (after.starts_with("をかく")
                || after.starts_with("をかい")
                || after.starts_with("をかき"))
            && (prev_ends("よみにくい", "読みにくい") || prev_ends("よみやすい", "読みやすい")) =>
        {
            1500
        }
        '自' if reading == "じしん"
            && surface == "自信"
            && (after.starts_with("がある")
                || after.starts_with("がない")
                || after.starts_with("がなかっ")
                || after.starts_with("をも")
                || after.starts_with("にな")
                || after.starts_with("をつけ")
                || after.starts_with("をなく")
                || after.starts_with("をうしな")) =>
        {
            1400
        }
        '精' if reading == "せいど"
            && surface == "精度"
            && (prev_ends("へんかんの", "変換の")
                || prev_ends("にんしきの", "認識の")
                || prev_ends("にゅうりょくの", "入力の")
                || after.starts_with("をたか")
                || after.starts_with("をあげ")
                || after.starts_with("があが")
                || after.starts_with("がたか")
                || after.starts_with("がひく")
                || after.starts_with("がおち")
                || after.starts_with("をかいぜん")
                || after.starts_with("をこうじょう")
                || after.starts_with("がよ")
                || after.starts_with("がわる")) =>
        {
            1400
        }
        '負' if reading.starts_with('お')
            && (prev_ends("せきにんを", "責任を")
                || prev_ends("きずを", "傷を")
                || prev_ends("ふたんを", "負担を")
                || prev_ends("ぎむを", "義務を")
                || prev_ends("しゃっきんを", "借金を")
                || prev_ends("けがを", "怪我を")) =>
        {
            1400
        }
        '応' if reading.starts_with("こたえ")
            && (prev_ends("きたいに", "期待に")
                || prev_ends("ようぼうに", "要望に")
                || prev_ends("ようきゅうに", "要求に")
                || prev_ends("こえに", "声に")
                || prev_ends("しんらいに", "信頼に")
                || prev_ends("ねがいに", "願いに")) =>
        {
            1400
        }
        '効' if reading.starts_with('き')
            && (prev_ends("くすりが", "薬が")
                || prev_ends("くすりも", "薬も")
                || prev_ends("くすりは", "薬は")
                || prev_ends("くーらーが", "クーラーが")
                || prev_ends("えあこんが", "エアコンが")
                || prev_ends("れいぼうが", "冷房が")
                || prev_ends("だんぼうが", "暖房が")
                || prev_ends("まほうが", "魔法が")
                || prev_ends("こうかが", "効果が")) =>
        {
            1400
        }
        '利' if reading.starts_with('き')
            && (prev_ends("ぶれーきが", "ブレーキが")
                || prev_ends("ぶれーきも", "ブレーキも")
                || prev_ends("ゆうずうが", "融通が")
                || prev_ends("ゆうずうの", "融通の")
                || prev_ends("みとおしが", "見通しが")
                || prev_ends("みとおしの", "見通しの")
                || prev_ends("きが", "気が")
                || prev_ends("きの", "気の")) =>
        {
            2400
        }
        '聴' if reading.starts_with('き')
            && (prev_ends("おんがくを", "音楽を")
                || prev_ends("きょくを", "曲を")
                || prev_ends("らじおを", "ラジオを")
                || prev_ends("うたを", "歌を")) =>
        {
            1600
        }
        '計' if reading.starts_with("はか")
            && (prev_ends("じかんを", "時間を")
                || prev_ends("たいおんを", "体温を")
                || prev_ends("たいむを", "タイムを")) =>
        {
            2400
        }
        '量' if reading.starts_with("はか")
            && (prev_ends("たいじゅうを", "体重を")
                || prev_ends("おもさを", "重さを")
                || prev_ends("ぶんりょうを", "分量を")
                || prev_ends("ようりょうを", "容量を")) =>
        {
            2400
        }
        '測' if reading.starts_with("はか")
            && (prev_ends("おんどを", "温度を")
                || prev_ends("すいおんを", "水温を")
                || prev_ends("きおんを", "気温を")
                || prev_ends("きょりを", "距離を")
                || prev_ends("たかさを", "高さを")
                || prev_ends("ながさを", "長さを")
                || prev_ends("めんせきを", "面積を")
                || prev_ends("すいしんを", "水深を")
                || prev_ends("しりょくを", "視力を")
                || prev_ends("けつあつを", "血圧を")
                || prev_ends("しんちょうを", "身長を")) =>
        {
            2400
        }
        '収' if reading == "しゅうしゅう"
            && surface == "収拾"
            && (after.starts_with("がつか")
                || after.starts_with("がつく")
                || after.starts_with("をはか")) =>
        {
            2600
        }
        '納' if reading.starts_with("おさめ")
            && (prev_ends("ぜいきんを", "税金を")
                || prev_ends("かいひを", "会費を")
                || prev_ends("がくひを", "学費を")
                || prev_ends("じゅぎょうりょうを", "授業料を")
                || prev_ends("ねんぐを", "年貢を")) =>
        {
            2000
        }
        '修' if reading.starts_with("おさめ")
            && (prev_ends("がくもんを", "学問を")
                || prev_ends("かていを", "課程を")
                || prev_ends("たんいを", "単位を")) =>
        {
            2400
        }
        '精' if reading == "せいさん"
            && surface == "精算"
            && (prev_ends("かいけいを", "会計を")
                || prev_ends("こうつうひを", "交通費を")
                || prev_ends("こうつうひの", "交通費の")
                || prev_ends("けいひを", "経費を")
                || prev_ends("けいひの", "経費の")
                || prev_ends("りょうきんを", "料金を")
                || prev_ends("りょうきんの", "料金の")
                || prev_ends("だいきんを", "代金を")
                || prev_ends("だいきんの", "代金の")
                || after == "き"
                || after.starts_with("きを")
                || after.starts_with("きで")
                || after.starts_with("きに")
                || after.starts_with("きが")
                || after.starts_with("きは")) =>
        {
            2400
        }
        '勘' if reading == "かんじょう"
            && surface == "勘定"
            && (after.starts_with("をはら")
                || after.starts_with("をおねがい")
                || after.starts_with("をすま")
                || prev_ends("お", "")) =>
        {
            2600
        }
        '教' if reading == "きょうかい"
            && surface == "教会"
            && (after.starts_with("にいく")
                || after.starts_with("にいっ")
                || after.starts_with("へいく")
                || after.starts_with("のかね")
                || after.starts_with("でけっこん")) =>
        {
            1400
        }
        '帰' if reading.starts_with("かえ")
            && (prev_ends("いえに", "家に")
                || prev_ends("いえにはやく", "家に早く")
                || prev_ends("じたくに", "自宅に")
                || prev_ends("じっかに", "実家に")
                || prev_ends("くにに", "国に")) =>
        {
            1600
        }
        '謝' if reading.starts_with("あやま")
            && (prev_contains("けんか", "喧嘩")
                || prev_contains("ごめん", "")
                || prev_contains("もうしわけ", "申し訳")
                || prev_contains("すなおに", "素直に")) =>
        {
            1600
        }
        '低' if surface == "低音"
            && reading == "ていおん"
            && (prev_contains("いやほん", "イヤホン")
                || prev_contains("へっどほん", "ヘッドホン")
                || prev_contains("すぴーかー", "スピーカー")
                || prev_contains("おんしつ", "音質")) =>
        {
            1600
        }
        '買' if surface == "買い"
            && reading == "かい"
            && after.starts_with("たい")
            && (prev_ends("すまほを", "スマホを")
                || prev_ends("ぱそこんを", "パソコンを")
                || prev_ends("ほんを", "本を")
                || prev_ends("ふくを", "服を")
                || prev_ends("くつを", "靴を")
                || prev_ends("げーむを", "ゲームを")
                || prev_ends("くるまを", "車を")
                || prev_ends("かめらを", "カメラを")
                || prev_ends("ちけっとを", "チケットを")
                || prev_ends("あたらしいのを", "新しいのを")
                || prev_contains("たんじょうびに", "誕生日に")) =>
        {
            2400
        }
        '荒' if surface == "荒い"
            && reading == "あらい"
            && before.is_empty()
            && ctx.is_empty()
            && after.starts_with("ながらも") =>
        {
            2600
        }
        'し' if surface == "しよ"
            && reading == "しよ"
            && after.starts_with('う')
            && (prev_ends("かれーに", "カレーに")
                || prev_ends("らーめんに", "ラーメンに")
                || prev_ends("うどんに", "うどんに")
                || prev_ends("そばに", "そばに")
                || prev_ends("ぱすたに", "パスタに")
                || prev_ends("ぴざに", "ピザに")
                || prev_ends("すしに", "寿司に")
                || prev_ends("ていしょくに", "定食に")
                || prev_ends("べんとうに", "弁当に")
                || ((prev_contains("ごはんは", "ご飯は")
                    || prev_contains("ごはんは", "ごはんは")
                    || prev_contains("ひるは", "昼は")
                    || prev_contains("ばんは", "晩は"))
                    && prev_ends("に", "に"))) =>
        {
            1200
        }
        _ => 0,
    }
}
