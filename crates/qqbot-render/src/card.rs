use serde_json::{json, Value};

use crate::svg::MAX_DIMENSION;

/// 卡片默认宽度。
///
/// 曾经四个插件各写一个（980 / 900 / 1000 / 1000）—— 宽度不影响行高，
/// 所以谁也没错，只是同一件事有四种写法。统一之后卡片外观会变，
/// 这是有意接受的（见 docs/adr/0001-plugin-outbound-refactor.md 第 7 条）。
pub const CARD_DEFAULT_WIDTH: u32 = 1000;

// ---- 几何常量 ----
//
// 这几个数字就是 card.svg / sections.svg / lines.svg 里写死的排版：
//
// | 常量 | 模板里的位置 |
// |---|---|
// | 首行 y = 156 | `{{ 156 + loop.index0 * 48 }}` |
// | 行距 48 | 同上，`loop.index0 * 48` |
// | 页脚余量 40 | 页脚在 `height - 24`，比最后一行再低 16px |
//
// `card.svg` 与 `sections.svg` **共用同一套几何**（sections.svg 里的小标题也
// 占一行，所以它的 `loop.index0` 与普通行是同一个基准）。原来这四个数字在 4
// 个插件里各写了一遍，改模板的人不一定会去改插件 —— 于是模板改了、插件没改，
// 页脚就压住最后一行，而且照样渲染成功，只是难看。
//
// 长文卡（`lines.svg`）的几何是另一套：它有橙色横幅和灰底注释框，
// 首行不可能与表格卡对齐。所以**高度公式按模板分支**，见 [`Card::height`]。
//
// ⚠️ 改这里必须同步改 templates/*.svg 里的字面量：模板是数据，常量是代码，
// 编译器连不到一起。`lines.svg` 里的 y 坐标全部由本文件算好塞进数据
// （`lines[].y` / `note.lines[].y`），所以那边**不重算**几何。

/// 表格卡（`card.svg` / `sections.svg`）第一行基线的 y 坐标。
pub const CARD_FIRST_ROW_Y: u32 = 156;
/// 表格卡的行距（每多一行增加的高度）。
pub const CARD_ROW_HEIGHT: u32 = 48;
/// 最后一行到卡片底边的余量，用来给页脚（`height - 24`）腾地方。
pub const CARD_FOOTER_MARGIN: u32 = 40;

// ---- 长文卡（`lines.svg`）几何 ----

/// 正文第一行基线的 y 坐标（橙色横幅与标题行之下）。
pub const LINES_FIRST_ROW_Y: u32 = 470;
/// 正文行距：与表格卡一致，视觉上两张卡的字重相同。
pub const LINES_ROW_HEIGHT: u32 = 48;
/// 正文与注释框之间的空隙。
pub const LINES_NOTE_GAP: u32 = 24;
/// 注释框上下内边距。
pub const LINES_NOTE_PAD_Y: u32 = 24;
/// 注释框行距（微语字号更小，行距也收紧）。
pub const LINES_NOTE_ROW_HEIGHT: u32 = 44;
/// 正文左右内边距（相对卡片左边界）。
pub const LINES_PADDING_X: u32 = 60;
/// 正文字号（也是折行的度量单位）。
pub const LINES_FONT_SIZE: u32 = 26;
/// 注释框左右内边距（相对卡片左边界，比正文再内缩一点）。
pub const LINES_NOTE_PAD_X: u32 = 20;
/// 注释字号。
pub const LINES_NOTE_FONT_SIZE: u32 = 24;

/// 卡片上的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardRow {
    /// 普通行：左边标签，右边数值。
    Item { label: String, value: String },
    /// 分段小标题：独占一行，没有右值。用它（且无段落行）的卡片走 `sections.svg`。
    Section { label: String },
    /// 长文段落：自动折成多行、独占整宽。用它或 [`CardRow::Note`] 的卡片走 `lines.svg`。
    Paragraph { text: String },
    /// 底部注释（早报的「微语」那类）：灰底框，排在正文之后、页脚之前。
    ///
    /// 一张卡只画**第一个** `Note`；多出来的按普通段落排出去 ——
    /// 宁可位置不对，也不要悄悄吞掉文字。
    Note { text: String },
}

impl CardRow {
    /// 左标签（前两种行才有；段落与注释返回文本本身）。
    pub fn label(&self) -> &str {
        match self {
            CardRow::Item { label, .. }
            | CardRow::Section { label }
            | CardRow::Paragraph { text: label }
            | CardRow::Note { text: label } => label,
        }
    }

    /// 右值；只有 `Item` 有。
    pub fn value(&self) -> Option<&str> {
        match self {
            CardRow::Item { value, .. } => Some(value),
            _ => None,
        }
    }

    /// 是否是分段小标题。
    fn is_section(&self) -> bool {
        matches!(self, CardRow::Section { .. })
    }

    /// 是否是长文段落。
    fn is_paragraph(&self) -> bool {
        matches!(self, CardRow::Paragraph { .. })
    }

    /// 是否是底部注释。
    fn is_note(&self) -> bool {
        matches!(self, CardRow::Note { .. })
    }

    /// 转成模板要的行对象。
    ///
    /// `sections.svg` 靠 `row.section` 的真假决定画成小标题还是普通行；
    /// 普通行**不写** `section` 键 —— MiniJinja 里未定义的键就是假值。
    /// 段落与注释行只给数据用（`lines.svg` 读的是 `lines` / `note`，不是 `rows`），
    /// 保留在这里是为了 `rows` 永远能完整回放出调用方塞进去的内容。
    fn to_value(&self) -> Value {
        match self {
            CardRow::Item { label, value } => json!({ "label": label, "value": value }),
            CardRow::Section { label } => json!({ "section": true, "label": label }),
            CardRow::Paragraph { text } => json!({ "paragraph": true, "text": text }),
            CardRow::Note { text } => json!({ "note": true, "text": text }),
        }
    }
}

/// 一张卡片：标题 + 若干行 + 可选页脚 + 宽度。
///
/// 调用方只管内容，几何（行距、页脚位置、用哪个模板、输出倍率）全在这里 ——
/// 这是本次重构要收拢的东西：原来每个调用点都得知道首行 y=156、行距 48、
/// 页脚在 `height-24` 才能把高度算对。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// 卡片标题。
    pub title: String,
    /// 内容行，按插入顺序渲染。
    pub rows: Vec<CardRow>,
    /// 页脚；`None` 表示用模板默认值。
    pub footer: Option<String>,
    /// 头部横幅里的大字（长文卡专用，日报用来放「星期二」）。
    ///
    /// 表格卡没有这个位置，所以设了也不显示 —— 模板里根本不读它。
    pub subtitle: Option<String>,
    /// 标题行右侧的小字（长文卡专用，日报用来放日期）。
    pub stamp: Option<String>,
    /// 卡片宽度（SVG 用户坐标）。
    pub width: u32,
}

impl Card {
    /// 新卡片：默认宽度、无页脚（页脚交给模板的 `default("qqbot")`）。
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
            footer: None,
            subtitle: None,
            stamp: None,
            width: CARD_DEFAULT_WIDTH,
        }
    }

    /// 追加一行「左标签 + 右值」。
    pub fn row(self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.push_row(CardRow::Item { label: label.into(), value: value.into() })
    }

    /// 追加一个分段小标题。
    ///
    /// 只要有一行是 Section（且没有段落行），整张卡片就换成 `sections.svg` ——
    /// 调用方不需要再自己选模板名。
    pub fn section(self, label: impl Into<String>) -> Self {
        self.push_row(CardRow::Section { label: label.into() })
    }

    /// 追加一段长文（自动折行）。
    pub fn paragraph(self, text: impl Into<String>) -> Self {
        self.push_row(CardRow::Paragraph { text: text.into() })
    }

    /// 追加一段底部注释（灰底框，只画第一段）。
    pub fn note(self, text: impl Into<String>) -> Self {
        self.push_row(CardRow::Note { text: text.into() })
    }

    /// 追加一行（`CardRow` 原样交给卡片）。
    ///
    /// 给「手里已经是一堆 `CardRow`」的调用点用（三角洲的行是先算出来的）：
    /// 调用点不该为了放进卡片再抄一遍 `match` —— 那正是新增行类型时会漏掉、
    /// 又要回来逐个改的地方。
    pub fn push(self, row: CardRow) -> Self {
        self.push_row(row)
    }

    /// 头部横幅里的大字。
    pub fn subtitle(self, text: impl Into<String>) -> Self {
        Self { subtitle: Some(text.into()), ..self }
    }

    /// 标题行右侧的小字。
    pub fn stamp(self, text: impl Into<String>) -> Self {
        Self { stamp: Some(text.into()), ..self }
    }

    /// 覆盖页脚。不设则走模板默认值。
    pub fn footer(self, text: impl Into<String>) -> Self {
        Self { footer: Some(text.into()), ..self }
    }

    /// 覆盖宽度。
    pub fn width(self, width: u32) -> Self {
        Self { width, ..self }
    }

    /// 卡片高度（SVG 用户坐标）。
    ///
    /// 输出像素是这个值再乘渲染倍率（见 [`Card::fit_scale`]），所以断言尺寸时
    /// 记得乘。用 `saturating_*` 是为了「算不出来也不要 panic」——
    /// 行数多到回绕的卡片本来就渲染不出来，但让它在这里炸掉会连累整条消息链。
    pub fn height(&self) -> u32 {
        if self.is_longform() {
            let body = (self.body_lines().len() as u32).saturating_mul(LINES_ROW_HEIGHT);
            let note = self
                .note_block()
                .map_or(0, |block| LINES_NOTE_GAP.saturating_add(block.height));
            LINES_FIRST_ROW_Y
                .saturating_add(body)
                .saturating_add(note)
                .saturating_add(CARD_FOOTER_MARGIN)
        } else {
            CARD_FIRST_ROW_Y
                .saturating_add((self.rows.len() as u32).saturating_mul(CARD_ROW_HEIGHT))
                .saturating_add(CARD_FOOTER_MARGIN)
        }
    }

    /// 渲染倍率的自适应值。
    ///
    /// `MAX_DIMENSION`（4096）限制的是**输出像素**，所以长文卡不能无脑用 2.0：
    /// 15 条早报折完 30 行约 2000 用户坐标，2.0 会直接超过上限（`BadSize`，
    /// 整张卡片发不出去）。这里在 `2.0 / 1.5 / 1.0` 三档里取放得下的最高档；
    /// 连 1.0 都放不下（某天条目特别多）时只缩倍率、绝不丢内容 ——
    /// 字小一点还能读，少几条新闻就是错的了。
    pub fn fit_scale(&self, preferred: f32) -> f32 {
        let preferred = if preferred.is_finite() && preferred > 0.0 { preferred } else { 1.0 };
        let max = MAX_DIMENSION as f32;
        let height = self.height() as f32;
        let width = self.width as f32;

        for tier in [2.0f32, 1.5, 1.0] {
            if tier <= preferred && height * tier <= max && width * tier <= max {
                return tier;
            }
        }
        // 三档都放不下：缩到刚好装得下。0.1 是下限，免得算出个 0 让渲染器
        // 直接报尺寸非法（那种输入本来就该失败，但失败要可读）。
        (max / height).min(preferred).max(0.1)
    }

    /// 该用哪个模板：有段落或注释行就 `lines.svg`，否则看有没有分段行。
    ///
    /// 顺序是刻意的：长文卡里**可以**夹分段行，而表格卡里不可能夹段落行
    /// （那会需要另一套几何）。所以「长文」的判定优先。
    pub fn template(&self) -> &'static str {
        if self.is_longform() {
            "lines.svg"
        } else if self.has_section() {
            "sections.svg"
        } else {
            "card.svg"
        }
    }

    /// 没有内容行。调用点用它决定「上游没数据」的回复，
    /// 免得渲染出一张只有标题和页脚的空卡片。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 卡片数据。
    ///
    /// `footer` 为 `None` 时**不放**这个键：模板里写的是
    /// `{{ footer | default("qqbot") }}`，塞一个 `null` 进去不会走 default，
    /// 页脚会变成空串。`subtitle` / `stamp` 同理。
    pub fn to_data(&self) -> Value {
        let mut data = json!({
            "title": self.title,
            "rows": self.rows.iter().map(CardRow::to_value).collect::<Vec<_>>(),
            "width": self.width,
            "height": self.height(),
        });
        let Some(obj) = data.as_object_mut() else {
            return data;
        };

        if let Some(footer) = &self.footer {
            obj.insert("footer".to_string(), Value::String(footer.clone()));
        }
        if let Some(subtitle) = &self.subtitle {
            obj.insert("subtitle".to_string(), Value::String(subtitle.clone()));
        }
        if let Some(stamp) = &self.stamp {
            obj.insert("stamp".to_string(), Value::String(stamp.clone()));
        }

        if self.is_longform() {
            // 长文卡的 y 坐标在这里算好：模板只负责画，不再自己乘行距。
            // 两处各算一次是排版错位的经典来源（改了一边忘了另一边）。
            let lines: Vec<Value> = self
                .body_lines()
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    json!({
                        "y": LINES_FIRST_ROW_Y + index as u32 * LINES_ROW_HEIGHT,
                        "text": text,
                    })
                })
                .collect();
            obj.insert("lines".to_string(), Value::Array(lines));

            if let Some(block) = self.note_block() {
                let note_lines: Vec<Value> = block
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        json!({
                            "y": block.top
                                + LINES_NOTE_PAD_Y
                                + LINES_NOTE_ROW_HEIGHT * (index as u32 + 1)
                                - 12,
                            "text": text,
                        })
                    })
                    .collect();
                obj.insert(
                    "note".to_string(),
                    json!({ "top": block.top, "height": block.height, "lines": note_lines }),
                );
            }
        }
        data
    }

    fn push_row(mut self, row: CardRow) -> Self {
        self.rows.push(row);
        self
    }

    fn has_section(&self) -> bool {
        self.rows.iter().any(CardRow::is_section)
    }

    /// 是否是长文卡（有段落行或注释行）。
    fn is_longform(&self) -> bool {
        self.rows.iter().any(|row| row.is_paragraph() || row.is_note())
    }

    /// 正文折行后的全部行文本（不含注释）。
    ///
    /// 只有**第一个** `Note` 会进注释框，后面的按普通段落排 ——
    /// 位置不对总比丢字好。
    fn body_lines(&self) -> Vec<String> {
        let max_em = self.max_line_em();
        let mut out = Vec::new();
        let mut note_taken = false;
        for row in &self.rows {
            match row {
                CardRow::Paragraph { text } => out.extend(wrap_text(text, max_em)),
                CardRow::Note { text } => {
                    if note_taken {
                        out.extend(wrap_text(text, max_em));
                    }
                    note_taken = true;
                }
                CardRow::Item { .. } | CardRow::Section { .. } => {}
            }
        }
        out
    }

    /// 注释框：位置、高度与折好的行。
    fn note_block(&self) -> Option<NoteBlock> {
        let text = self.rows.iter().find_map(|row| match row {
            CardRow::Note { text } => Some(text.as_str()),
            _ => None,
        })?;
        let inner_em = self
            .width
            .saturating_sub(2 * (LINES_PADDING_X + LINES_NOTE_PAD_X)) as f32
            / LINES_NOTE_FONT_SIZE as f32;
        let lines = wrap_text(text, inner_em);
        let height = LINES_NOTE_PAD_Y
            .saturating_mul(2)
            .saturating_add((lines.len() as u32).saturating_mul(LINES_NOTE_ROW_HEIGHT));
        let top = LINES_FIRST_ROW_Y
            .saturating_add((self.body_lines().len() as u32).saturating_mul(LINES_ROW_HEIGHT))
            .saturating_add(LINES_NOTE_GAP);
        Some(NoteBlock { top, height, lines })
    }

    /// 一行正文能放多少「字号单位」的宽度。
    fn max_line_em(&self) -> f32 {
        let usable = self.width.saturating_sub(2 * LINES_PADDING_X) as f32;
        usable / LINES_FONT_SIZE as f32
    }
}

/// 注释框的排版结果。
struct NoteBlock {
    top: u32,
    height: u32,
    lines: Vec<String>,
}

/// 把一段文字按「字号单位」的宽度折成多行。
///
/// 为什么是**估算**而不是问渲染器要真实字宽：折行结果决定卡片高度，
/// 而高度必须能在 `cargo test` 里断言。真实字宽依赖本机装了哪些字体
/// （usvg 的 fontdb 读系统字体），同一份数据在不同机器上会折出不同行数 ——
/// 那会让几何断言变成机器相关的，等于没断言。
///
/// 估算规则（宁可高估，估低了才会溢出边框）：
/// - ASCII 字母数字按 0.55 字号（微软雅黑大写字宽约 0.6）
/// - 空格 0.3，其余 ASCII 符号 0.5
/// - 中文与全角标点一律 1.0
///
/// 断行按「词」而不是按字：连续 ASCII 字母数字算一个词，中文逐字。
/// 纯按字切会把 `DeepSeek` 断成 `Deep`/`Seek`，而早报里这种词不少。
pub fn wrap_text(text: &str, max_em: f32) -> Vec<String> {
    if max_em.is_nan() || max_em <= 0.0 {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut used = 0.0f32;
        for token in words(para) {
            let width: f32 = token.chars().map(char_em).sum();
            let blank = token.trim().is_empty();
            if used + width > max_em && !line.is_empty() {
                // 行首禁则：不能以「，。」这类收尾标点开头。做法是把上一行最后一个
                // 字一起带到下一行（标点跟着它走），宁可这一行少一个字。
                // 没有这条时，续行会以逗号起头 —— 中文排版里那是明显的瑕疵，
                // 而早报这种「一句长话」几乎每条都会撞上。
                let carry = match (starts_with_closing_punctuation(&token), line.chars().count() > 1) {
                    (true, true) => line.pop(),
                    _ => None,
                };
                // 上一行的宽度不用回退：`line` 马上被 `take` 清空、`used` 紧随其后
                // 归零，回退只会是「赋值后立即被覆盖」。
                out.push(std::mem::take(&mut line));
                used = 0.0;
                if let Some(ch) = carry {
                    line.push(ch);
                    used = char_em(ch);
                }
                if blank {
                    // 折行处的空格不要：SVG 里它只会把下一行推右一点。
                    continue;
                }
            }
            if line.is_empty() && blank {
                continue;
            }
            // 单个词就比整行还宽（超长英文串、URL）：按字硬切，别让它溢出边框。
            if line.is_empty() && width > max_em {
                let mut chunk = String::new();
                let mut chunk_used = 0.0f32;
                for ch in token.chars() {
                    let w = char_em(ch);
                    if chunk_used + w > max_em && !chunk.is_empty() {
                        out.push(std::mem::take(&mut chunk));
                        chunk_used = 0.0;
                    }
                    chunk.push(ch);
                    chunk_used += w;
                }
                line = chunk;
                used = chunk_used;
                continue;
            }
            line.push_str(&token);
            used += width;
        }
        out.push(line);
    }
    out
}

/// 切词：连续 ASCII 字母数字算一个词，其余字符（中文、标点）各算一个。
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut ascii_run = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '\'' || ch == '-' || ch == '.' || ch == '_' {
            ascii_run.push(ch);
            continue;
        }
        if !ascii_run.is_empty() {
            out.push(std::mem::take(&mut ascii_run));
        }
        out.push(ch.to_string());
    }
    if !ascii_run.is_empty() {
        out.push(ascii_run);
    }
    out
}

/// 单个字符占几个字号单位（见 [`wrap_text`] 的说明）。
fn char_em(ch: char) -> f32 {
    match ch {
        ' ' => 0.3,
        c if c.is_ascii() => {
            if c.is_ascii_alphanumeric() { 0.55 } else { 0.5 }
        }
        _ => 1.0,
    }
}

/// 是不是「只能收尾、不能起头」的标点。
///
/// 中文排版的**行首禁则**：逗号、句号、右括号这类标点出现在行首时，
/// 读者会先看到一条悬空的标点，再回头找上句的结尾。早报这种长句几乎每条
/// 都会撞上，所以折行时要把上一行的最后一个字带下来（见 [`wrap_text`]）。
fn starts_with_closing_punctuation(token: &str) -> bool {
    matches!(
        token.chars().next(),
        Some(
            '，' | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
                | '》'
                | '」'
                | '』'
                | '”'
                | '’'
                | '…'
                | '%'
                | ','
                | '.'
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 高度公式：156（首行）+ 行数 × 48（行距）+ 40（页脚余量）。
    #[test]
    fn height_counts_the_first_row_the_gaps_and_the_footer() {
        // 空卡片仍然是标题 + 分割线 + 页脚那么高，不是 0。
        assert_eq!(Card::new("t").height(), CARD_FIRST_ROW_Y + CARD_FOOTER_MARGIN);
        assert_eq!(Card::new("t").height(), 196);

        assert_eq!(Card::new("t").row("甲", "1").height(), 156 + 48 + 40);
        assert_eq!(Card::new("t").row("甲", "1").height(), 244);

        assert_eq!(
            Card::new("t").row("甲", "1").section("段").row("乙", "2").height(),
            156 + 3 * 48 + 40
        );
        assert_eq!(
            Card::new("t").row("甲", "1").section("段").row("乙", "2").height(),
            340
        );
    }

    /// 分段行决定模板：有 Section 就必须走 sections.svg，
    /// 否则小标题会被当成「左标签 + 右值」画出来。
    #[test]
    fn template_follows_the_presence_of_a_section() {
        assert_eq!(Card::new("t").template(), "card.svg");
        assert_eq!(Card::new("t").row("甲", "1").template(), "card.svg");
        assert_eq!(Card::new("t").section("段").template(), "sections.svg");
        assert_eq!(Card::new("t").row("甲", "1").section("段").template(), "sections.svg");
    }

    /// 段落 / 注释行把卡片切成长文模板；长文判定优先于分段。
    #[test]
    fn template_follows_paragraphs_and_notes() {
        assert_eq!(Card::new("t").paragraph("正文").template(), "lines.svg");
        assert_eq!(Card::new("t").note("微语").template(), "lines.svg");
        assert_eq!(Card::new("t").section("段").paragraph("正文").template(), "lines.svg");
    }

    #[test]
    fn is_empty_only_when_there_are_no_rows() {
        assert!(Card::new("t").is_empty());
        assert!(!Card::new("t").row("甲", "1").is_empty());
        // 只有小标题也算有内容 —— 调用点不必区分两种行。
        assert!(!Card::new("t").section("段").is_empty());
        assert!(!Card::new("t").paragraph("正文").is_empty());
    }

    /// 字段形状：模板靠这些键取值。
    #[test]
    fn to_data_carries_title_rows_and_geometry() {
        let data = Card::new("标题").row("甲", "1").section("段").to_data();
        assert_eq!(data["title"], "标题");
        assert_eq!(data["width"], CARD_DEFAULT_WIDTH);
        assert_eq!(data["height"], 156 + 2 * 48 + 40);

        let rows = data["rows"].as_array().expect("rows 必须是数组");
        assert_eq!(rows.len(), 2);
        // 普通行：label + value，**不写** section 键（未定义即假值）。
        assert_eq!(rows[0]["label"], "甲");
        assert_eq!(rows[0]["value"], "1");
        assert!(rows[0].get("section").is_none(), "普通行不该带 section: {}", rows[0]);
        // 分段行：section 为真，且没有 value。
        assert_eq!(rows[1]["section"], true);
        assert_eq!(rows[1]["label"], "段");
        assert!(rows[1].get("value").is_none(), "小标题不该有右值: {}", rows[1]);
    }

    /// footer / subtitle / stamp 为 None 时**不含**这些键 —— 否则模板的
    /// `default("qqbot")` 不生效，页脚会渲染成空串。
    #[test]
    fn to_data_omits_the_optional_header_keys_until_they_are_set() {
        let data = Card::new("t").to_data();
        for key in ["footer", "subtitle", "stamp"] {
            assert!(data.get(key).is_none(), "不设 {key} 时不能放这个键，否则模板 default 失效: {data}");
        }

        let with = Card::new("t").footer("共 3 条").subtitle("星期二").stamp("2026-11-17");
        let data = with.to_data();
        assert_eq!(data["footer"], "共 3 条");
        assert_eq!(data["subtitle"], "星期二");
        assert_eq!(data["stamp"], "2026-11-17");
    }

    #[test]
    fn width_overrides_the_default() {
        assert_eq!(Card::new("t").width, CARD_DEFAULT_WIDTH);
        let card = Card::new("t").width(720);
        assert_eq!(card.width, 720);
        assert_eq!(card.to_data()["width"], 720);
        assert_eq!(card.height(), Card::new("t").height(), "宽度不影响高度");
    }

    #[test]
    fn row_accessors_expose_both_shapes() {
        let item = CardRow::Item { label: "甲".into(), value: "1".into() };
        assert_eq!(item.label(), "甲");
        assert_eq!(item.value(), Some("1"));

        let section = CardRow::Section { label: "段".into() };
        assert_eq!(section.label(), "段");
        assert_eq!(section.value(), None, "小标题没有右值");

        let para = CardRow::Paragraph { text: "正文".into() };
        assert_eq!(para.label(), "正文");
        assert_eq!(para.value(), None, "段落没有右值");
    }

    // ---- 折行 ----

    /// 折行按字号单位累加：一行能放多少「字」完全由宽度与字号算出来，
    /// 不依赖本机字体 —— 否则几何断言就成了机器相关的（见 `wrap_text`）。
    #[test]
    fn wrapping_fills_the_line_before_it_breaks() {
        // 1000 宽、左右各 60、字号 26 → (1000-120)/26 = 33.8 个字
        let card = Card::new("t").paragraph("字".repeat(40));
        let max_em = card.max_line_em();
        assert!((max_em - 33.846).abs() < 0.01, "可放宽度算错了: {max_em}");

        let lines = card.body_lines();
        assert_eq!(lines.len(), 2, "40 字在 33 字一行下应当折成 2 行：{lines:?}");
        assert_eq!(lines[0].chars().count(), 33);
        assert_eq!(lines[1].chars().count(), 7);
    }

    /// 半角字符算半个字宽：同一行能塞更多。
    #[test]
    fn ascii_counts_as_half_width() {
        // 33.8 个字号单位 ≈ 61 个 ASCII 字母（0.55 每个）—— 取 40 个稳妥
        let lines = wrap_text(&"a".repeat(40), 33.8);
        assert_eq!(lines.len(), 1, "40 个半角字母不该折行：{lines:?}");
        let lines = wrap_text(&"a".repeat(70), 33.8);
        assert_eq!(lines.len(), 2, "70 个半角字母应当折行：{lines:?}");
    }

    /// 英数串按词断行：`DeepSeek` 不能被切成 `Deep` / `Seek`。
    ///
    /// 这条是真实踩点的形状 —— 早报里要出现 `DeepSeek`、`WTT`、`4比1` 这类词，
    /// 纯按字切会让它们断在中间，读起来像两个词。
    #[test]
    fn ascii_words_are_not_split_mid_word() {
        // 6 个字宽：5 个汉字占满，第 6 个位置放「日」，`报` 折到下一行时
        // 与 `DeepSeek`（8 × 0.55 = 4.4）一起放进 6 字的余量里。
        let lines = wrap_text("科创科创板日报DeepSeek", 6.0);
        assert_eq!(
            lines.iter().map(|line| line.as_str()).collect::<Vec<_>>(),
            vec!["科创科创板日", "报DeepSeek"],
            "英文词必须整体落在一行里"
        );
        assert!(!lines.iter().any(|line| line.ends_with("Deep")), "{lines:?}");
    }

    /// 单个词比整行还宽（超长 URL）：硬切，不能溢出卡片。
    #[test]
    fn a_token_wider_than_the_line_is_hard_split() {
        let lines = wrap_text("https://example.com/a/very/long/path", 8.0);
        assert!(lines.len() > 1, "{lines:?}");
        for line in &lines {
            let width: f32 = line.chars().map(char_em).sum();
            assert!(width <= 8.0, "切完仍然超宽：{line} ({width})");
        }
    }

    /// 换行符是硬换行：段落里的 `\n` 各自成行，不被合并。
    #[test]
    fn explicit_newlines_survive() {
        assert_eq!(wrap_text("甲\n乙", 33.8), vec!["甲".to_string(), "乙".to_string()]);
    }

    /// 行首禁则：续行不能以「，。」这类标点起头。
    ///
    /// 这道题是渲染出来才发现的（早报第 10~15 条续行以逗号开头），
    /// 做法是把上一行最后一个字带下来 —— 所以断点会比"塞满"早一个字。
    #[test]
    fn closing_punctuation_never_starts_a_line() {
        // 6 个字宽：前 6 字占满，第 7 个字符是「，」
        let lines = wrap_text("一二三四五六，七八九", 6.0);
        assert_eq!(
            lines.iter().map(|line| line.as_str()).collect::<Vec<_>>(),
            vec!["一二三四五", "六，七八九"],
            "逗号必须留在上一行末尾那个字的后面"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with('，') && !line.starts_with('。')),
            "{lines:?}"
        );

        // 半角标点同样处理。
        let ascii = wrap_text("abcdefg, hij", 4.0);
        assert!(ascii.iter().all(|line| !line.starts_with(',')), "{ascii:?}");
    }

    /// 一整行只有一个字时不能再往外带：「带下来」会把上一行清空。
    #[test]
    fn the_carry_never_empties_the_previous_line() {
        let lines = wrap_text("甲，乙", 1.0);
        assert!(lines.iter().all(|line| !line.is_empty()), "{lines:?}");
    }

    // ---- 长文卡的几何 ----

    /// 长文卡高度 = 首行 470 + 折行数 × 48 + 注释框（含空隙）+ 页脚余量 40。
    #[test]
    fn longform_height_counts_wrapped_lines_and_the_note() {
        let card = Card::new("早报").paragraph("字".repeat(33));
        assert_eq!(card.body_lines().len(), 1);
        assert_eq!(card.height(), LINES_FIRST_ROW_Y + LINES_ROW_HEIGHT + CARD_FOOTER_MARGIN);

        // 33 字 → 1 行；66 字 → 2 行，注释框再加 24 空隙 + 24*2 内边距 + 44 一行
        let with_note = Card::new("早报").paragraph("字".repeat(66)).note("微语");
        let note_height = LINES_NOTE_PAD_Y * 2 + LINES_NOTE_ROW_HEIGHT;
        assert_eq!(
            with_note.height(),
            LINES_FIRST_ROW_Y + 2 * LINES_ROW_HEIGHT + LINES_NOTE_GAP + note_height + 40
        );
    }

    /// 注释框里的行同样折行，框高跟着长 —— 否则长微语会溢出灰底框。
    #[test]
    fn the_note_box_grows_with_its_wrapped_lines() {
        let short = Card::new("早报").note("微语");
        let long = Card::new("早报").note("微".repeat(120));
        assert_eq!(short.note_block().unwrap().lines.len(), 1);
        assert!(long.note_block().unwrap().lines.len() > 1);
        assert!(
            long.note_block().unwrap().height > short.note_block().unwrap().height,
            "长微语的框必须更高"
        );
    }

    /// 只有第一个 Note 进灰底框，后面的按正文排 —— 不丢字。
    #[test]
    fn only_the_first_note_gets_the_box() {
        let card = Card::new("早报").note("第一段").note("第二段");
        assert_eq!(card.note_block().unwrap().lines, vec!["第一段".to_string()]);
        assert!(
            card.body_lines().iter().any(|line| line == "第二段"),
            "第二段必须作为正文出现：{:?}",
            card.body_lines()
        );
    }

    /// 长文卡的数据：`lines[].y` 由本文件算好，模板不重算几何。
    #[test]
    fn longform_data_carries_precomputed_y_coordinates() {
        let card = Card::new("早报")
            .subtitle("星期二")
            .stamp("2026-11-17")
            .paragraph("一")
            .paragraph("二")
            .note("微语");
        let data = card.to_data();

        let lines = data["lines"].as_array().expect("lines 必须是数组");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["y"], LINES_FIRST_ROW_Y);
        assert_eq!(lines[1]["y"], LINES_FIRST_ROW_Y + LINES_ROW_HEIGHT);
        assert_eq!(lines[1]["text"], "二");

        let note = &data["note"];
        assert_eq!(note["top"], LINES_FIRST_ROW_Y + 2 * LINES_ROW_HEIGHT + LINES_NOTE_GAP);
        assert_eq!(note["height"], LINES_NOTE_PAD_Y * 2 + LINES_NOTE_ROW_HEIGHT);
        let note_lines = note["lines"].as_array().expect("note.lines 必须是数组");
        assert_eq!(note_lines[0]["text"], "微语");
        // 基线在框内：比框顶高，比框底低。
        let baseline = note_lines[0]["y"].as_u64().unwrap();
        let top = note["top"].as_u64().unwrap();
        let bottom = top + note["height"].as_u64().unwrap();
        assert!(baseline > top && baseline < bottom, "{baseline} 不在 {top}..{bottom}");

        // 表格卡不该带这些键（模板里根本没有这些位置）。
        assert!(Card::new("t").row("甲", "1").to_data().get("lines").is_none());
    }

    // ---- 输出倍率 ----

    /// 三档量化：放得下就用高档，放不下就降档。
    ///
    /// 高度 = 470 + 行数 × 48 + 40，所以档位分界是
    /// `48n ≤ 2048`（2.0）与 `48n ≤ 2730`（1.5）。
    #[test]
    fn fit_scale_picks_the_highest_tier_that_fits() {
        // 表格卡很矮：2.0 放得下。
        assert_eq!(Card::new("t").row("甲", "1").fit_scale(2.0), 2.0);

        // 35 行 → 510 + 35×48 = 2190：2.0 会变 4380，必须降到 1.5。
        let long = Card::new("早报").paragraph("字".repeat(33 * 35));
        assert_eq!(long.height(), 2190, "构造的卡片行数不对");
        assert_eq!(long.fit_scale(2.0), 1.5);

        // 48 行 → 2814：1.5 也要 4221，只能 1.0。
        let longer = Card::new("早报").paragraph("字".repeat(33 * 48));
        assert_eq!(longer.height(), 2814, "构造的卡片行数不对");
        assert_eq!(longer.fit_scale(2.0), 1.0);
    }

    /// 连 1.0 都放不下：缩倍率、不丢内容（也不许算出 0 或负数）。
    #[test]
    fn fit_scale_shrinks_below_one_instead_of_dropping_content() {
        let huge = Card::new("早报").paragraph("字".repeat(33 * 120));
        assert!(huge.height() > MAX_DIMENSION, "构造的卡片不够高：{}", huge.height());
        let scale = huge.fit_scale(2.0);
        assert!(scale < 1.0, "{scale}");
        assert!(scale > 0.0, "{scale}");
        assert!(
            (huge.height() as f32) * scale <= MAX_DIMENSION as f32 + 1.0,
            "缩完仍然放不下：{} × {scale}",
            huge.height()
        );
    }

    /// 调用方要更低的倍率时不被抬高。
    #[test]
    fn fit_scale_never_exceeds_the_preferred_value() {
        assert_eq!(Card::new("t").row("甲", "1").fit_scale(1.0), 1.0);
        assert_eq!(Card::new("t").row("甲", "1").fit_scale(0.0), 1.0, "非法值退回 1.0");
    }

    /// 宽度也受 4096 约束：宽到离谱的卡片同样得降倍率。
    #[test]
    fn fit_scale_respects_the_width_limit_too() {
        let wide = Card::new("t").row("甲", "1").width(3000);
        assert_eq!(wide.fit_scale(2.0), 1.0, "3000 宽 ×2 会超上限");
    }
}
