//! 标题格式化（deadbeef 的 `pl_format_title` / `tf_*`）。
//!
//! 这里有两套语法，C 侧也是两套：
//!
//! * **v1**（`pl_format_title`）：单字符占位符，`%a - %t`、`%l`、`%n`…… 见 [`format_v1`]。
//! * **v2**（`tf_compile` / `tf_eval`）：`%artist%`、`[...]` 可选块、`$if()` 一类函数，见 [`compile`]。
//!
//! `plt_sort_v2` 用的是 v2，`pl_format_title` 用的是 v1，`tf_import_legacy` 负责把 v1 转成 v2。
//!
//! 全部纯 Rust、零 unsafe。**遇到不认识的函数名就编译失败**（C 侧也是返回 NULL）——
//! 宁可明确报错，也不悄悄输出错误文本。

use std::collections::HashMap;

/// 一条轨道的取值来源。用闭包而不是 trait，是为了让 host 侧不用为"取 meta"再写一层结构。
pub struct Fields<'a> {
    /// 取元数据。键已经小写归一（`:URI` 这类私有键保持原样）。
    pub get: &'a dyn Fn(&str) -> Option<String>,
    /// 音频时长（秒），`%length%` / `%l` 用。
    pub duration: f32,
    /// 当前播放位置（秒），`%e` 用。
    pub elapsed: f32,
    /// 选中项总时长与个数（`%L` / `%X`）。
    pub selected_secs: f32,
    pub selected_n: usize,
    /// 声道数（`%Z`），0 表示不知道。
    pub channels: i32,
}

impl<'a> Fields<'a> {
    fn raw(&self, key: &str) -> Option<String> {
        (self.get)(&key.to_ascii_lowercase())
    }

    /// 组合字段：`artist` 一路往下退，和 C 的 `a_fields` 一致。
    fn first_of(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| self.raw(k).filter(|v| !v.is_empty()))
    }

    fn artist(&self) -> Option<String> {
        self.first_of(&["artist", "album artist", "albumartist", "band", "composer", "performer"])
    }

    fn album_artist(&self) -> Option<String> {
        self.first_of(&["album artist", "albumartist", "band", "artist", "composer", "performer"])
    }

    fn uri(&self) -> String {
        self.raw(":uri").unwrap_or_default()
    }

    /// 文件名去掉扩展名——`%t` / `%title%` 的兜底。
    fn stem_from_uri(&self) -> String {
        let uri = self.uri();
        let name = uri.rsplit(['/', '\\']).next().unwrap_or(&uri);
        match name.rfind('.') {
            Some(p) if p > 0 => name[..p].to_string(),
            _ => name.to_string(),
        }
    }

    fn file_name(&self) -> String {
        let uri = self.uri();
        uri.rsplit(['/', '\\']).next().unwrap_or(&uri).to_string()
    }

    fn dir_name(&self) -> String {
        let uri = self.uri();
        let parent = match uri.rfind(['/', '\\']) {
            Some(p) => &uri[..p],
            None => return String::new(),
        };
        parent.rsplit(['/', '\\']).next().unwrap_or("").to_string()
    }

    fn dir_path(&self) -> String {
        let uri = self.uri();
        match uri.rfind(['/', '\\']) {
            Some(p) => uri[..p].to_string(),
            None => String::new(),
        }
    }

    /// track 字段：`1` → `01`，`12` 原样，非纯数字原样（C 的 `_get_tracknumber_from_string`）。
    fn track_number(&self) -> Option<String> {
        let v = self.raw("track")?;
        if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
            if v.len() == 1 {
                return Some(format!("{:02}", v.parse::<u32>().unwrap_or(0)));
            }
        }
        Some(v)
    }
}

/// `pl_format_time`：`t >= 0` 四舍五入；超过 1 小时带小时段；负数输出 `∞`。
pub fn format_time(t: f32) -> String {
    if !(t >= 0.0) {
        return "∞".to_string();
    }
    let t = t.round() as i64;
    let h = t / 3600;
    let m = (t - h * 3600) / 60;
    let s = t - h * 3600 - m * 60;
    if h != 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ======================================================================
// v1：单字符格式
// ======================================================================

/// v1 格式化。`escape` 为真时（`pl_format_title_escaped`）每个值都用单引号裹起来，
/// 内部的 `'` 写成 `\'`——这正是 C 侧 `escape_chars = "'"` 的效果。
pub fn format_v1(f: &Fields, fmt: &str, escape: bool) -> String {
    let mut out = String::new();
    let mut escape_slash = false;
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            break;
        }
        let k = chars[i];
        i += 1;

        // `%@name@`：任意键
        if k == '@' {
            let start = i;
            while i < chars.len() && chars[i] != '@' {
                i += 1;
            }
            let name: String = chars[start..i].iter().collect();
            let v = f.raw(&name).unwrap_or_default();
            push_value(&mut out, &v, escape, escape_slash);
            if i < chars.len() {
                i += 1; // 跳过结尾的 @
            }
            continue;
        }
        if k == '/' {
            escape_slash = true;
            continue;
        }

        let value: Option<String> = match k {
            'a' => {
                let mut v = f.artist();
                if let Some(c) = f.raw(":custom_title") {
                    v = Some(match v {
                        Some(a) => format!("[{c}] {a}"),
                        None => c,
                    });
                }
                Some(v.unwrap_or_else(|| "Unknown artist".to_string()))
            }
            't' => {
                let mut v = f.raw("title").filter(|s| !s.is_empty());
                if let Some(c) = f.raw(":custom_title") {
                    v = Some(match v {
                        Some(t) => format!("[{c}] {t}"),
                        None => c,
                    });
                }
                Some(v.unwrap_or_else(|| f.stem_from_uri()))
            }
            'b' => Some(f.raw("album").unwrap_or_else(|| "Unknown album".to_string())),
            'B' => f.album_artist(),
            'C' => f.raw("composer"),
            'n' => f.track_number(),
            'N' => f.raw("numtracks"),
            'y' => f.raw("year"),
            'Y' => f.raw("original_release_time").or_else(|| f.raw("original_release_year")).or_else(|| f.raw("year")),
            'g' => f.raw("genre"),
            'c' => f.raw("comment"),
            'r' => f.raw("copyright"),
            'l' => Some(format_time(f.duration)),
            'e' => Some(format_time(f.elapsed)),
            'f' => Some(f.file_name()),
            'F' => Some(f.uri()),
            'T' => f.raw(":tags"),
            'd' => Some(f.dir_name()),
            'D' => Some(f.dir_path()),
            'L' => Some(format_time(f.selected_secs)),
            'X' => Some(f.selected_n.to_string()),
            'Z' => Some(match f.channels {
                0 => String::new(),
                1 => "Mono".to_string(),
                2 => "Stereo".to_string(),
                n => format!("{n}ch Multichannel"),
            }),
            'V' => Some("ddb-rs".to_string()),
            other => {
                // 不认识的占位符：C 侧把字符原样吐出来
                out.push(other);
                continue;
            }
        };
        if let Some(v) = value {
            push_value(&mut out, &v, escape, escape_slash);
        }
    }
    out
}

fn push_value(out: &mut String, v: &str, escape: bool, escape_slash: bool) {
    if !escape {
        out.push_str(v);
        return;
    }
    out.push('\'');
    for ch in v.chars() {
        if ch == '\'' {
            out.push('\\');
            out.push(ch);
        } else if escape_slash && ch == '/' {
            // C 侧是 `\` + `/` 三个字符（要穿过两层转义）
            out.push('\\');
            out.push('\\');
            out.push('/');
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
}

// ======================================================================
// v2：`%field%` + `[...]` + `$func(...)`
// ======================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Text(String),
    Meta(String),
    /// `[...]`：内部结果为空则整块消失。
    Optional(Vec<Node>),
    Func(String, Vec<Vec<Node>>),
}

/// 编译结果是可执行的语法树，`tf_compile` 把它装箱后以裸指针交给调用方。
#[derive(Debug, Clone, PartialEq)]
pub struct Program(pub Vec<Node>);

#[derive(Debug, PartialEq)]
pub struct CompileError(pub String);

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 支持的函数名。**不在这张表里的就在编译期报错**，和 C 侧"返回 NULL"一致。
pub const FUNCS: &[&str] = &[
    "if", "if2", "if3", "ifequal", "ifgreater", "upper", "lower", "num", "pad", "left", "right", "len",
    "len2", "replace", "repeat", "and", "or", "not", "add", "sub", "mul", "div", "mod", "max", "min",
    "select", "cut", "insert", "longer", "strstr", "caps", "crlf",
];

pub fn compile(fmt: &str) -> Result<Program, CompileError> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut pos = 0;
    let (nodes, _) = parse_seq(&chars, &mut pos, &[])?;
    Ok(Program(nodes))
}

/// 解析一段序列，直到遇到 `terms` 里的某个字符（会吃掉它并回报）。
///
/// 终止符必须是一组而不是一个：`$if2(%a%,$lower(%b%))` 里，内层函数的 `)` 不能被外层
/// 当成参数分隔符——只有内层自己看到 `)` 才算它的结束。
fn parse_seq(
    chars: &[char],
    pos: &mut usize,
    terms: &[char],
) -> Result<(Vec<Node>, Option<char>), CompileError> {
    let mut out: Vec<Node> = Vec::new();
    let mut text = String::new();
    while *pos < chars.len() {
        let c = chars[*pos];
        if terms.contains(&c) {
            *pos += 1;
            flush(&mut out, &mut text);
            return Ok((out, Some(c)));
        }
        match c {
            '%' => {
                *pos += 1;
                if *pos < chars.len() && chars[*pos] == '%' {
                    // `%%` 是字面量百分号
                    *pos += 1;
                    text.push('%');
                    continue;
                }
                let start = *pos;
                let braced = *pos < chars.len() && chars[*pos] == '{';
                if braced {
                    *pos += 1;
                }
                while *pos < chars.len()
                    && !(braced && chars[*pos] == '}')
                    && !(!braced && chars[*pos] == '%')
                {
                    *pos += 1;
                }
                if *pos >= chars.len() {
                    return Err(CompileError("字段名没有闭合的 %".into()));
                }
                let name: String = chars[start..*pos].iter().collect();
                *pos += 1; // 吃掉闭合符
                flush(&mut out, &mut text);
                let name = name
                    .trim_start_matches('!')
                    .trim_start_matches('{')
                    .trim_end_matches('}')
                    .to_string();
                if name.is_empty() {
                    return Err(CompileError("空字段名".into()));
                }
                out.push(Node::Meta(name));
            }
            '[' => {
                *pos += 1;
                flush(&mut out, &mut text);
                let (inner, term) = parse_seq(chars, pos, &[']'])?;
                if term.is_none() {
                    return Err(CompileError("缺少闭合的 ']'".into()));
                }
                out.push(Node::Optional(inner));
            }
            ']' => return Err(CompileError("多了一个 ']'".into())),
            // 注意：`)` 和 `,` 只在函数参数或 terms 里才有结构意义。
            // 放在普通文本里（比如可选块 `[ (%genre%)]` 的那对括号）就是字面量。
            '$' => {
                *pos += 1;
                flush(&mut out, &mut text);
                let (name, args) = parse_func(chars, pos)?;
                out.push(Node::Func(name, args));
            }
            _ => {
                text.push(c);
                *pos += 1;
            }
        }
    }
    if !terms.is_empty() {
        return Err(CompileError(format!("缺少闭合的 '{}'", terms[0])));
    }
    flush(&mut out, &mut text);
    Ok((out, None))
}

fn flush(out: &mut Vec<Node>, text: &mut String) {
    if !text.is_empty() {
        out.push(Node::Text(std::mem::take(text)));
    }
}

fn parse_func(chars: &[char], pos: &mut usize) -> Result<(String, Vec<Vec<Node>>), CompileError> {
    let start = *pos;
    while *pos < chars.len() && chars[*pos] != '(' {
        if !(chars[*pos].is_ascii_alphanumeric() || chars[*pos] == '_') {
            return Err(CompileError(format!("函数名里出现 '{}'", chars[*pos])));
        }
        *pos += 1;
    }
    if *pos >= chars.len() {
        return Err(CompileError("函数没有 '('".into()));
    }
    let name: String = chars[start..*pos].iter().collect::<String>().to_ascii_lowercase();
    *pos += 1; // (
    if !FUNCS.contains(&name.as_str()) {
        return Err(CompileError(format!("不支持的函数 ${name}")));
    }
    let mut args = Vec::new();
    if *pos < chars.len() && chars[*pos] == ')' {
        *pos += 1;
        return Ok((name, args));
    }
    loop {
        let (nodes, term) = parse_seq(chars, pos, &[',', ')'])?;
        args.push(nodes);
        match term {
            Some(',') => continue,
            Some(')') => break,
            _ => return Err(CompileError(format!("${name} 参数没闭合"))),
        }
    }
    Ok((name, args))
}

/// 求值。
pub fn eval(p: &Program, f: &Fields) -> String {
    let mut s = String::new();
    eval_nodes(&p.0, f, &mut s);
    s
}

fn eval_nodes(nodes: &[Node], f: &Fields, out: &mut String) {
    eval_into(nodes, f, out);
}

/// 求值，并回报"这一层里有没有出现过有值的字段/函数"。
///
/// `[ ... ]` 的判定就是这个：C 侧编译成"条件块"，内部用 `fail_on_undef=1` 求值——
/// 只要有一个字段/函数给了值就保留（**包括块里的字面量**），一个都没有就整块丢掉。
/// 所以 `[ (%genre%)]` 在 genre 为空时连括号一起消失，而不是留下 " ()"。
fn eval_into(nodes: &[Node], f: &Fields, out: &mut String) -> bool {
    let mut any = false;
    for n in nodes {
        match n {
            Node::Text(t) => out.push_str(t),
            Node::Meta(k) => {
                let v = field_value(f, k);
                if !v.is_empty() {
                    any = true;
                }
                out.push_str(&v);
            }
            Node::Optional(inner) => {
                let mut tmp = String::new();
                if eval_into(inner, f, &mut tmp) {
                    out.push_str(&tmp);
                    any = true;
                }
            }
            Node::Func(name, args) => {
                let v = call(name, args, f);
                if !v.is_empty() {
                    any = true;
                }
                out.push_str(&v);
            }
        }
    }
    any
}

fn arg(args: &[Vec<Node>], i: usize, f: &Fields) -> String {
    match args.get(i) {
        Some(a) => {
            let mut s = String::new();
            eval_nodes(a, f, &mut s);
            s
        }
        None => String::new(),
    }
}

/// v2 的字段取值。
fn field_value(f: &Fields, key: &str) -> String {
    let k = key.to_ascii_lowercase();
    match k.as_str() {
        "artist" => f.artist().unwrap_or_default(),
        "album artist" | "albumartist" => f.album_artist().unwrap_or_default(),
        "title" => f.raw("title").filter(|s| !s.is_empty()).unwrap_or_else(|| f.stem_from_uri()),
        "genre" => f.raw("genre").unwrap_or_default(),
        "tracknumber" => f.track_number().unwrap_or_default(),
        "discnumber" => f.raw("disc").unwrap_or_default(),
        "totaldiscs" => f.raw("numdiscs").unwrap_or_default(),
        "track number" => f.raw("track").unwrap_or_default(),
        "length" => format_time(f.duration),
        "playback_time" | "elapsed" => format_time(f.elapsed),
        "date" => f.raw("year").unwrap_or_default(),
        "filename" => f.file_name(),
        "directory" => f.dir_name(),
        "directory_path" => f.dir_path(),
        "list_length" => format_time(f.selected_secs),
        "list_count" => f.selected_n.to_string(),
        "channels" => match f.channels {
            0 => String::new(),
            1 => "Mono".to_string(),
            2 => "Stereo".to_string(),
            n => format!("{n}ch Multichannel"),
        },
        other => f.raw(other).unwrap_or_default(),
    }
}

fn truthy(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t != "0"
}

fn call(name: &str, args: &[Vec<Node>], f: &Fields) -> String {
    match name {
        "if" => {
            // $if(cond, then[, else])；cond 求值成非空即真
            let cond = arg(args, 0, f);
            if truthy(&cond) {
                arg(args, 1, f)
            } else {
                arg(args, 2, f)
            }
        }
        "if2" => {
            // 第一个非空参数
            for i in 0..args.len().max(2) {
                let v = arg(args, i, f);
                if !v.is_empty() {
                    return v;
                }
            }
            String::new()
        }
        "if3" => {
            // $if3(a1,a2,a3,...)：第一个非空，都没有则空
            for i in 0..args.len() {
                let v = arg(args, i, f);
                if !v.trim().is_empty() {
                    return v;
                }
            }
            String::new()
        }
        "ifequal" => {
            // $ifequal(a,b,then[,else])
            if arg(args, 0, f) == arg(args, 1, f) {
                arg(args, 2, f)
            } else {
                arg(args, 3, f)
            }
        }
        "ifgreater" => {
            let a = arg(args, 0, f).trim().parse::<i64>().unwrap_or(0);
            let b = arg(args, 1, f).trim().parse::<i64>().unwrap_or(0);
            if a > b {
                arg(args, 2, f)
            } else {
                arg(args, 3, f)
            }
        }
        "longer" => {
            // $longer(a,b,then,else)：a 的时长比 b 长？
            let a = parse_dur(&arg(args, 0, f));
            let b = parse_dur(&arg(args, 1, f));
            if a > b {
                arg(args, 2, f)
            } else {
                arg(args, 3, f)
            }
        }
        "select" => {
            // $select(n, a0, a1, ...)：n 从 1 开始
            let n = arg(args, 0, f).trim().parse::<usize>().unwrap_or(0);
            arg(args, n, f)
        }
        "upper" => arg(args, 0, f).to_uppercase(),
        "lower" => arg(args, 0, f).to_lowercase(),
        "caps" => {
            // 首字母大写
            let s = arg(args, 0, f);
            let mut c = s.chars();
            match c.next() {
                Some(fc) => fc.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        }
        "num" => {
            // $num(x,n)：补零到 n 位
            let v = arg(args, 0, f).trim().parse::<i64>().unwrap_or(0);
            let n = arg(args, 1, f).trim().parse::<usize>().unwrap_or(0);
            format!("{v:0n$}")
        }
        "pad" => {
            let s = arg(args, 0, f);
            let n = arg(args, 1, f).trim().parse::<usize>().unwrap_or(0);
            let cur = s.chars().count();
            if cur >= n {
                s
            } else {
                s + &" ".repeat(n - cur)
            }
        }
        "left" | "cut" => {
            let s = arg(args, 0, f);
            let n = arg(args, 1, f).trim().parse::<usize>().unwrap_or(0);
            s.chars().take(n).collect()
        }
        "right" => {
            let s = arg(args, 0, f);
            let n = arg(args, 1, f).trim().parse::<usize>().unwrap_or(0);
            let total = s.chars().count();
            s.chars().skip(total.saturating_sub(n)).collect()
        }
        "insert" => {
            // $insert(str, insert, n)
            let s = arg(args, 0, f);
            let ins = arg(args, 1, f);
            let n = arg(args, 2, f).trim().parse::<usize>().unwrap_or(0);
            let mut out: String = s.chars().take(n).collect();
            out.push_str(&ins);
            out.extend(s.chars().skip(n));
            out
        }
        "len" | "len2" => {
            // len 是"字符数"，len2 也是（C 里两者差在 UTF-8 计数方式，这里统一按 char）
            arg(args, 0, f).chars().count().to_string()
        }
        "replace" => {
            // $replace(str, from, to)
            arg(args, 0, f).replace(&arg(args, 1, f), &arg(args, 2, f))
        }
        "repeat" => {
            let s = arg(args, 0, f);
            let n = arg(args, 1, f).trim().parse::<usize>().unwrap_or(0);
            s.repeat(n.min(4096))
        }
        "strstr" => arg(args, 0, f).find(&arg(args, 1, f)).map(|i| i.to_string()).unwrap_or_default(),
        "and" => {
            if truthy(&arg(args, 0, f)) && truthy(&arg(args, 1, f)) {
                "1".to_string()
            } else {
                String::new()
            }
        }
        "or" => {
            if truthy(&arg(args, 0, f)) || truthy(&args.get(1).map(|_| arg(args, 1, f)).unwrap_or_default()) {
                "1".to_string()
            } else {
                String::new()
            }
        }
        "not" => {
            if truthy(&arg(args, 0, f)) {
                String::new()
            } else {
                "1".to_string()
            }
        }
        "add" | "sub" | "mul" | "div" | "mod" | "max" | "min" => {
            let a = arg(args, 0, f).trim().parse::<i64>().unwrap_or(0);
            let b = arg(args, 1, f).trim().parse::<i64>().unwrap_or(0);
            let r = match name {
                "add" => a + b,
                "sub" => a - b,
                "mul" => a * b,
                "div" => {
                    if b == 0 {
                        0
                    } else {
                        a / b
                    }
                }
                "mod" => {
                    if b == 0 {
                        0
                    } else {
                        a % b
                    }
                }
                "max" => a.max(b),
                _ => a.min(b),
            };
            r.to_string()
        }
        "crlf" => "\r\n".to_string(),
        _ => String::new(),
    }
}

/// `m:ss` / `h:mm:ss` / 纯数字 → 秒
fn parse_dur(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if let Ok(v) = t.parse::<f64>() {
        return v;
    }
    let parts: Vec<&str> = t.split(':').collect();
    match parts.len() {
        2 => {
            let m = parts[0].parse::<f64>().unwrap_or(0.0);
            let s = parts[1].parse::<f64>().unwrap_or(0.0);
            m * 60.0 + s
        }
        3 => {
            let h = parts[0].parse::<f64>().unwrap_or(0.0);
            let m = parts[1].parse::<f64>().unwrap_or(0.0);
            let s = parts[2].parse::<f64>().unwrap_or(0.0);
            h * 3600.0 + m * 60.0 + s
        }
        _ => 0.0,
    }
}

/// `tf_import_legacy`：把 v1 单字符格式转成 v2 文本（C 侧写的缓冲区版本）。
pub fn import_legacy(fmt: &str) -> String {
    let map: HashMap<char, &str> = [
        ('a', "%artist%"),
        ('t', "%title%"),
        ('b', "%album%"),
        ('B', "%album artist%"),
        ('C', "%composer%"),
        ('n', "%tracknumber%"),
        ('N', "%total tracks%"),
        ('y', "%year%"),
        ('Y', "%original release time%"),
        ('g', "%genre%"),
        ('c', "%comment%"),
        ('r', "%copyright%"),
        ('l', "%length%"),
        ('f', "%filename%"),
        ('F', "%path%"),
        ('d', "%directory%"),
        ('D', "%directory path%"),
        ('T', "%tags%"),
        ('L', "%list length%"),
        ('X', "%list count%"),
        ('Z', "%channels%"),
    ]
    .into_iter()
    .collect();

    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&k) = chars.get(i) else { break };
        i += 1;
        if k == '@' {
            let start = i;
            while i < chars.len() && chars[i] != '@' {
                i += 1;
            }
            let name: String = chars[start..i].iter().collect();
            out.push('%');
            out.push_str(&name);
            out.push('%');
            i += 1;
        } else if k == '/' {
            // 转义开关没有 v2 对等物：丢掉，语义上只是"文件名里的斜杠要转义"
        } else if let Some(v2) = map.get(&k) {
            out.push_str(v2);
        } else {
            out.push('%');
            out.push(k);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(kv: &[(&str, &str)]) -> HashMap<String, String> {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// 把 map 包成一个 `Fields` 执行一段代码。
    /// （`Fields` 里的取值闭包必须活得比它久，所以只能在同一作用域里绑。）
    macro_rules! run {
        ($map:expr, |$f:ident| $body:expr) => {{
            let map = $map;
            let get = |k: &str| -> Option<String> { map.get(k).cloned() };
            let $f = Fields {
                get: &get,
                duration: 123.4,
                elapsed: 61.0,
                selected_secs: 300.0,
                selected_n: 5,
                channels: 2,
            };
            $body
        }};
    }

    #[test]
    fn v1_basic() {
        run!(m(&[("artist", "乐队"), ("title", "第一首"), ("track", "3")]), |f| {
            assert_eq!(format_v1(&f, "%a - %t", false), "乐队 - 第一首");
            assert_eq!(format_v1(&f, "%n", false), "03");
            assert_eq!(format_v1(&f, "%l", false), "2:03");
        });
    }

    #[test]
    fn v1_defaults_and_unknown_placeholder() {
        run!(m(&[(":uri", "/music/album/song.flac")]), |f| {
            assert_eq!(format_v1(&f, "%a", false), "Unknown artist");
            assert_eq!(format_v1(&f, "%b", false), "Unknown album");
            // 没有 title 就用文件名去扩展
            assert_eq!(format_v1(&f, "%t", false), "song");
            assert_eq!(format_v1(&f, "%f", false), "song.flac");
            assert_eq!(format_v1(&f, "%d", false), "album");
            assert_eq!(format_v1(&f, "%D", false), "/music/album");
            // 未知占位符原样吐出
            assert_eq!(format_v1(&f, "%q", false), "q");
            assert_eq!(format_v1(&f, "%@title@", false), "");
        });
    }

    #[test]
    fn v1_escaped_quotes_and_slashes() {
        run!(m(&[("title", "It's a/b")]), |f| {
            assert_eq!(format_v1(&f, "%t", true), "'It\\'s a/b'");
            assert_eq!(format_v1(&f, "%/%t", true), "'It\\'s a\\\\/b'");
        });
    }

    #[test]
    fn v2_meta_and_optional_block() {
        run!(m(&[("artist", "A"), ("album", "B")]), |f| {
            let p = compile("[%album% ]%artist% - %title%").unwrap();
            assert_eq!(eval(&p, &f), "B A - ");
            let p2 = compile("%artist%[ / %album%]").unwrap();
            assert_eq!(eval(&p2, &f), "A / B");
        });
        // 字段不存在 → 可选块整体消失
        run!(m(&[("artist", "A")]), |f| {
            let p3 = compile("%artist%[ (%genre%)]").unwrap();
            assert_eq!(eval(&p3, &f), "A");
        });
    }

    #[test]
    fn v2_functions() {
        run!(m(&[("artist", "ab"), ("track", "7"), ("year", "1999")]), |f| {
            assert_eq!(eval(&compile("$upper(%artist%)").unwrap(), &f), "AB");
            assert_eq!(eval(&compile("$num(%track%,3)").unwrap(), &f), "007");
            assert_eq!(eval(&compile("$if(%genre%,有,无)").unwrap(), &f), "无");
            assert_eq!(eval(&compile("$if2(%genre%,$lower(%artist%))").unwrap(), &f), "ab");
            assert_eq!(eval(&compile("$repeat(=,3)").unwrap(), &f), "===");
            assert_eq!(eval(&compile("$replace(%artist%,b,c)").unwrap(), &f), "ac");
            assert_eq!(eval(&compile("$add(%track%,3)").unwrap(), &f), "10");
        });
    }

    #[test]
    fn v2_unknown_function_fails_to_compile() {
        assert!(compile("$put(1,2)").is_err());
        assert!(compile("%artist%[").is_err());
        assert!(compile("%artist").is_err());
        run!(m(&[]), |f| {
            assert_eq!(eval(&compile("%%").unwrap(), &f), "%");
        });
    }

    #[test]
    fn legacy_conversion_matches_v2() {
        run!(m(&[("artist", "A"), ("title", "T"), ("track", "1")]), |f| {
            let v2 = import_legacy("%a - %t (%n)");
            assert_eq!(v2, "%artist% - %title% (%tracknumber%)");
            assert_eq!(eval(&compile(&v2).unwrap(), &f), "A - T (01)");
        });
    }

    #[test]
    fn time_formats() {
        assert_eq!(format_time(-1.0), "∞");
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(59.6), "1:00");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(3725.4), "1:02:05");
    }
}
