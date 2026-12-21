//! Pure-Rust JavaScript console source rewriting mirroring upstream `cdp_repl.py`.
//!
//! V8 supports REPL mode (`let`/`const`/`class` redeclaration and top-level
//! `await`); JavaScriptCore does not. Upstream's strategy splits declarations
//! into a one-time lexical declaration prelude (`let name;`, ignoring
//! `ALREADY_DECLARED`) and repeatable assignments (`void (name = expr)`), rather
//! than lowering to `var` which would overwrite `window.name` or `window.length`.
//!
//! Because lexical scanning without a full parser can misjudge edge cases,
//! callers with a device `Runtime.parse` / `Runtime.evaluate` channel should
//! validate rewritten output and execute the declaration prelude before running
//! the rewritten expression.

use std::collections::HashSet;

/// Maximum number of trailing statement boundaries upstream inspects when
/// isolating a returnable final expression inside an async wrapper.
pub const LAST_STATEMENT_CANDIDATES: usize = 4;

/// Substring reported by JavaScriptCore when a global lexical binding already
/// exists (harmless on redeclaration), as opposed to bindings that cannot be
/// declared as `let` (such as `let top` or an existing `var`/`function`).
pub const ALREADY_DECLARED: &str = "Can't create duplicate variable: ";

const LINE_READS_ON_AFTER: &str = ",=:+-*/%&|^<>?.(![{~";
const LINE_READS_ON_BEFORE: &str = ".+-*/%&|^<>?:,=([`";
const BEFORE_A_REGEX: &str = "(,=:[!&|?{};+-*%<>~^";
const KEYWORDS_BEFORE_A_REGEX: &[&str] = &[
    "return",
    "typeof",
    "case",
    "do",
    "else",
    "in",
    "of",
    "instanceof",
    "new",
    "delete",
    "void",
    "throw",
    "yield",
    "await",
];
const CONTROL_KEYWORDS: &[&str] = &["if", "for", "while", "switch", "with", "catch"];
const STATEMENT_KEYWORDS: &[&str] = &[
    "if", "for", "while", "do", "switch", "try", "return", "throw", "break", "continue", "var",
    "let", "const", "debugger", "with",
];
const NON_SHORTHAND_KEYWORDS: &[&str] = &[
    "if", "for", "while", "do", "switch", "try", "return", "throw", "break", "continue", "var",
    "let", "const", "class", "function", "debugger", "with",
];

/// Result of splitting top-level declarations into repeatable assignments plus
/// the binding names to declare beforehand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenDeclarations {
    /// Rewritten JavaScript source.
    pub source: String,
    /// Byte offsets into `source` where a top-level statement may start.
    pub boundaries: Vec<usize>,
    /// Subset of `boundaries` where a rewritten variable declaration begins.
    pub declaration_offsets: HashSet<usize>,
    /// Names to declare beforehand with `let` (`let`, `const`, and `class`).
    pub lexical: Vec<String>,
    /// Names to declare beforehand with `var` (used when `in_async` is true).
    pub variables: Vec<String>,
}

/// Prelude declaration statements derived from a device probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationPlan {
    pub bulk_lexical: Option<String>,
    pub bulk_variables: Option<String>,
    pub single_lexical: Vec<String>,
    pub single_variables: Vec<String>,
}

enum DeclarationMatch {
    Variable { is_var: bool, keyword_end: usize },
    Class { name: String },
    Function { name: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParenKind {
    Control,
    FuncHeader,
    Other,
}

/// Result of rewriting console input for JavaScriptCore evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewrittenConsoleExpression {
    /// Rewritten JavaScript source ready for `Runtime.evaluate`.
    pub expression: String,
    /// Whether `expression` evaluates to a wrapper Promise that must be
    /// settled via `Runtime.awaitPromise`.
    pub awaited: bool,
}

/// Rewrite console input for JavaScriptCore evaluation, reporting whether
/// top-level `await` was wrapped into an async IIFE whose returned Promise
/// must be settled via `Runtime.awaitPromise`.
pub fn rewrite_console_input(input: &str) -> RewrittenConsoleExpression {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return RewrittenConsoleExpression {
            expression: input.to_string(),
            awaited: false,
        };
    }
    if is_object_literal_candidate(trimmed) {
        let wrapped = format!("({trimmed})");
        if has_top_level_await(&wrapped) {
            return RewrittenConsoleExpression {
                expression: wrap_top_level_await(&wrapped),
                awaited: true,
            };
        }
        return RewrittenConsoleExpression {
            expression: wrapped,
            awaited: false,
        };
    }
    if has_top_level_await(trimmed) {
        return RewrittenConsoleExpression {
            expression: wrap_top_level_await(trimmed),
            awaited: true,
        };
    }
    RewrittenConsoleExpression {
        expression: rewrite_lexical_declarations(input),
        awaited: false,
    }
}

/// Rewrite console input for JavaScriptCore evaluation:
/// 1. Wrap bare object literal candidates (`{a: 1}`) as `({a: 1})`.
/// 2. Wrap top-level `await` into `(async () => { ... return (<last_expr>); })()`,
///    guarding against unhandled-rejection noise while awaiting.
/// 3. Otherwise rewrite top-level `let`/`const`/`class` declarations via
///    [`rewrite_lexical_declarations`].
///
/// For `let`/`const`/`class` bindings, callers with a live session should also
/// execute the prelude from [`rewrite_declarations`] +
/// [`declaration_probe_expression`] + [`declaration_statements`] so names like
/// `let name = "x"` stay lexical rather than writing `window.name`.
pub fn rewrite_console_expression(input: &str) -> String {
    rewrite_console_input(input).expression
}

/// Return `true` when `input` looks like a bare JavaScript object literal
/// (such as `{a: 1}`, `{}`, `{...obj}`, or `{m() {}}`) that would otherwise be
/// parsed as a block statement when evaluated at the console top level.
pub fn is_object_literal_candidate(input: &str) -> bool {
    let trimmed = input.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    let Some(close_end) = find_matching_brace(trimmed, 0) else {
        return false;
    };
    if close_end != trimmed.len() {
        return false;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let Some(entries) = split_top_level_object_entries(inner) else {
        return false;
    };
    if entries.is_empty() {
        return true;
    }
    entries.iter().all(|entry| is_valid_object_entry(entry))
}

/// Return `true` when `input` contains an `await` keyword at top-level function
/// depth, outside strings, template text, comments, regex literals, property
/// accesses (`.await`), object keys (`{ await: 1 }`), and nested functions,
/// arrows, or class bodies.
pub fn has_top_level_await(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut previous = '\0';
    let mut word_before = "";
    let mut postfix = false;

    let mut block_stack: Vec<bool> = Vec::new();
    let mut fn_depth: usize = 0;
    let mut paren_stack: Vec<ParenKind> = Vec::new();
    let mut bracket_depth: usize = 0;
    let mut template_depths: Vec<usize> = Vec::new();
    let mut pending_fn_at_paren: Option<usize> = None;
    let mut just_closed_method_parens = false;
    let mut arrow_expr_depths: Vec<(usize, bool)> = Vec::new();

    while pos < bytes.len() {
        let ch = match input[pos..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if ch.is_whitespace() {
            if ch == '\n' {
                let total_depth = block_stack.len() + paren_stack.len() + bracket_depth;
                let reads_on =
                    (previous != '\0' && LINE_READS_ON_AFTER.contains(previous) && !postfix)
                        || KEYWORDS_BEFORE_A_REGEX.contains(&word_before);
                if let Some(&(depth, has_body)) = arrow_expr_depths.last() {
                    if total_depth == depth && has_body && !reads_on {
                        let next_pos = skip_ws_and_comments(input, pos + ch.len_utf8());
                        let continues = next_pos < bytes.len()
                            && input[next_pos..].chars().next().is_some_and(|next| {
                                LINE_READS_ON_BEFORE.contains(next)
                                    && !input[next_pos..].starts_with("++")
                                    && !input[next_pos..].starts_with("--")
                            });
                        if !continues {
                            arrow_expr_depths.pop();
                        }
                    }
                }
            }
            pos += ch.len_utf8();
            continue;
        }
        if input[pos..].starts_with("//") {
            pos = skip_line_comment(input, pos);
            continue;
        }
        if input[pos..].starts_with("/*") {
            pos = skip_block_comment(input, pos);
            continue;
        }

        // Track whether the expression body of a concise arrow has started.
        if let Some((_, has_body)) = arrow_expr_depths.last_mut() {
            if !*has_body {
                *has_body = true;
            }
        }

        if ch == '\'' || ch == '"' {
            pos = skip_quoted(input, pos);
            previous = ch;
            word_before = "";
            postfix = false;
            just_closed_method_parens = false;
            continue;
        }
        if ch == '`' {
            let (next_pos, hit_sub) = scan_template_segment(input, pos + 1);
            pos = next_pos;
            if hit_sub {
                template_depths.push(block_stack.len());
                block_stack.push(false);
                previous = '{';
            } else {
                previous = '`';
            }
            word_before = "";
            postfix = false;
            just_closed_method_parens = false;
            continue;
        }
        if ch == '/'
            && (previous == '\0'
                || BEFORE_A_REGEX.contains(previous)
                || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            pos = skip_regex(input, pos);
            previous = 'r';
            word_before = "";
            postfix = false;
            just_closed_method_parens = false;
            continue;
        }
        if let Some(word_end) = match_word(input, pos) {
            let word = &input[pos..word_end];
            if word == "await" && previous != '.' && fn_depth == 0 && arrow_expr_depths.is_empty() {
                let after = skip_ws_and_comments(input, word_end);
                let is_property_key = bytes.get(after) == Some(&b':');
                if !is_property_key {
                    return true;
                }
            }
            if previous != '.' && (word == "function" || word == "class") {
                pending_fn_at_paren = Some(paren_stack.len());
            }
            previous = input[..word_end].chars().last().unwrap_or('\0');
            word_before = word;
            postfix = false;
            just_closed_method_parens = false;
            pos = word_end;
            continue;
        }
        if input[pos..].starts_with("=>") {
            let after = skip_ws_and_comments(input, pos + 2);
            if bytes.get(after) == Some(&b'{') {
                pending_fn_at_paren = Some(paren_stack.len());
            } else {
                let total_depth = block_stack.len() + paren_stack.len() + bracket_depth;
                arrow_expr_depths.push((total_depth, false));
            }
            previous = '>';
            word_before = "";
            postfix = false;
            just_closed_method_parens = false;
            pos += 2;
            continue;
        }

        let total_depth_before = block_stack.len() + paren_stack.len() + bracket_depth;
        if ch == ',' || ch == ';' {
            while let Some(&(depth, _)) = arrow_expr_depths.last() {
                if total_depth_before <= depth {
                    arrow_expr_depths.pop();
                } else {
                    break;
                }
            }
        }

        let is_single_op = ch == '+' || ch == '-';
        match ch {
            '(' => {
                let kind = if CONTROL_KEYWORDS.contains(&word_before) {
                    ParenKind::Control
                } else if pending_fn_at_paren == Some(paren_stack.len()) {
                    ParenKind::FuncHeader
                } else {
                    ParenKind::Other
                };
                paren_stack.push(kind);
                just_closed_method_parens = false;
            }
            ')' => {
                let popped = paren_stack.pop();
                let new_total = block_stack.len() + paren_stack.len() + bracket_depth;
                while let Some(&(depth, _)) = arrow_expr_depths.last() {
                    if new_total < depth {
                        arrow_expr_depths.pop();
                    } else {
                        break;
                    }
                }
                just_closed_method_parens =
                    popped == Some(ParenKind::Other) && !block_stack.is_empty();
            }
            '[' => {
                bracket_depth += 1;
                just_closed_method_parens = false;
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                let new_total = block_stack.len() + paren_stack.len() + bracket_depth;
                while let Some(&(depth, _)) = arrow_expr_depths.last() {
                    if new_total < depth {
                        arrow_expr_depths.pop();
                    } else {
                        break;
                    }
                }
                just_closed_method_parens = false;
            }
            '{' => {
                let is_fn_body = if pending_fn_at_paren == Some(paren_stack.len()) {
                    pending_fn_at_paren = None;
                    true
                } else {
                    just_closed_method_parens
                };
                block_stack.push(is_fn_body);
                if is_fn_body {
                    fn_depth += 1;
                }
                just_closed_method_parens = false;
            }
            '}' => {
                if let Some(is_fn_body) = block_stack.pop() {
                    if is_fn_body {
                        fn_depth = fn_depth.saturating_sub(1);
                    }
                }
                let new_total = block_stack.len() + paren_stack.len() + bracket_depth;
                while let Some(&(depth, _)) = arrow_expr_depths.last() {
                    if new_total < depth {
                        arrow_expr_depths.pop();
                    } else {
                        break;
                    }
                }
                just_closed_method_parens = false;
                if template_depths.last() == Some(&block_stack.len()) {
                    template_depths.pop();
                    let (next_pos, hit_sub) = scan_template_segment(input, pos + 1);
                    pos = next_pos;
                    if hit_sub {
                        template_depths.push(block_stack.len());
                        block_stack.push(false);
                        previous = '{';
                    } else {
                        previous = '`';
                    }
                    word_before = "";
                    postfix = false;
                    continue;
                }
            }
            _ => {
                just_closed_method_parens = false;
            }
        }

        postfix = is_single_op && previous == ch;
        previous = ch;
        word_before = "";
        pos += ch.len_utf8();
    }
    false
}

/// Rewrite top-level `let`, `const`, and `class` declarations into repeatable
/// assignment expressions (`void (x = ...)` / `void (Foo = class Foo {});`).
///
/// Mirrors upstream `cdp_repl.py`'s strategy so names are never lowered to `var`
/// (which would pollute `window.name` / `window.length`). Callers evaluating
/// against JavaScriptCore should pair this with [`rewrite_declarations`],
/// [`declaration_probe_expression`], and [`declaration_statements`] to declare
/// each name once with `let <name>;` (ignoring [`ALREADY_DECLARED`]) before
/// executing the rewritten code.
pub fn rewrite_lexical_declarations(input: &str) -> String {
    rewrite_declarations(input, false).source
}

/// Port of upstream `cdp_repl.py::rewrite_declarations`.
///
/// Turns top-level `let`/`const`/`class` declarations into `void (...)`
/// assignments and collects the names to declare beforehand with `let` or `var`.
/// When `in_async` is true (inside the async wrapper created for top-level
/// `await`), `var`, `function`, and destructuring declarations are also turned
/// into assignments so they do not become local to the wrapper.
pub fn rewrite_declarations(source: &str, in_async: bool) -> RewrittenDeclarations {
    let mut out = String::with_capacity(source.len() + 32);
    let mut boundaries = vec![0usize];
    let mut declaration_offsets = HashSet::new();
    let mut lexical = Vec::new();
    let mut variables = Vec::new();

    let mut depth: isize = 0;
    let mut statement_start = true;
    let mut previous = '\0';
    let mut word_before = "";
    let mut postfix = false;
    let mut closing = false;
    let mut declaring_lexical: Option<bool> = None; // Some(true)=lexical, Some(false)=variables
    let mut expect_name = false;
    let mut line_ended_at: Option<usize> = None;

    let mut pos = 0;
    let bytes = source.as_bytes();
    while pos < bytes.len() {
        let ch = match source[pos..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n' {
            if ch == '\n' && depth == 0 {
                let reads_on =
                    (previous != '\0' && LINE_READS_ON_AFTER.contains(previous) && !postfix)
                        || KEYWORDS_BEFORE_A_REGEX.contains(&word_before)
                        || expect_name;
                if declaring_lexical.is_some() && line_ended_at.is_none() && !reads_on {
                    line_ended_at = Some(out.len());
                }
                statement_start = statement_start || !reads_on;
                boundaries.push(out.len() + 1);
            }
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }
        if source[pos..].starts_with("//") {
            let end = skip_line_comment(source, pos);
            out.push_str(&source[pos..end]);
            pos = end;
            continue;
        }
        if source[pos..].starts_with("/*") {
            let end = skip_block_comment(source, pos);
            out.push_str(&source[pos..end]);
            pos = end;
            continue;
        }
        if let Some(ended_at) = line_ended_at.take() {
            let is_inc_dec = source[pos..].starts_with("++") || source[pos..].starts_with("--");
            if LINE_READS_ON_BEFORE.contains(ch) && !is_inc_dec {
                statement_start = false;
            } else {
                out.push_str(");");
                declaring_lexical = None;
                boundaries.retain(|&b| b <= ended_at);
                boundaries.push(out.len());
            }
        }

        let mut suffix = "";
        let mut is_regex = false;
        let mut is_word = false;
        let end: usize;

        if ch == '\'' || ch == '"' {
            end = skip_quoted(source, pos);
        } else if ch == '`' {
            end = skip_template(source, pos);
        } else if ch == '/'
            && (previous == '\0'
                || BEFORE_A_REGEX.contains(previous)
                || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            end = skip_regex(source, pos);
            is_regex = true;
        } else if let Some(word_end) = match_word(source, pos) {
            is_word = true;
            end = word_end;
            let word = &source[pos..end];
            if let Some(is_lexical) = declaring_lexical {
                if expect_name {
                    if is_lexical {
                        lexical.push(word.to_string());
                    } else {
                        variables.push(word.to_string());
                    }
                    if !has_initializer(source, end) {
                        suffix = " = undefined";
                    }
                    expect_name = false;
                }
            } else if statement_start && depth == 0 {
                if let Some(decl) = match_declaration(source, pos) {
                    match decl {
                        DeclarationMatch::Variable {
                            is_var,
                            keyword_end,
                        } => {
                            let pattern = is_pattern_start(source, keyword_end);
                            if in_async || (!is_var && !pattern) {
                                declaration_offsets.insert(out.len());
                                out.push_str("void (");
                                declaring_lexical = Some(!is_var);
                                expect_name = !pattern;
                                statement_start = false;
                                pos = keyword_end;
                                while pos < bytes.len()
                                    && (bytes[pos] == b' ' || bytes[pos] == b'\t')
                                {
                                    pos += 1;
                                }
                                continue;
                            }
                        }
                        DeclarationMatch::Class { name } => {
                            out.push_str("void (");
                            out.push_str(&name);
                            out.push_str(" = ");
                            lexical.push(name);
                            closing = true;
                        }
                        DeclarationMatch::Function { name } if in_async => {
                            out.push_str("void (");
                            out.push_str(&name);
                            out.push_str(" = ");
                            variables.push(name);
                            closing = true;
                        }
                        DeclarationMatch::Function { .. } => {}
                    }
                }
            }
        } else {
            end = pos + ch.len_utf8();
            expect_name = false;
            if ch == '(' || ch == '[' || ch == '{' {
                depth += 1;
            } else if ch == ')' || ch == ']' || ch == '}' {
                depth -= 1;
                if ch == '}' && depth == 0 && closing {
                    closing = false;
                    suffix = ");";
                }
            } else if depth == 0 && declaring_lexical.is_some() {
                if ch == ',' {
                    expect_name = true;
                } else if ch == ';' {
                    out.push(')');
                    declaring_lexical = None;
                }
            }
        }

        let is_single_op = end == pos + 1 && (ch == '+' || ch == '-');
        out.push_str(&source[pos..end]);
        out.push_str(suffix);

        postfix = is_single_op && previous == ch;
        if is_regex {
            previous = 'r';
            word_before = "";
        } else {
            previous = source[..end].chars().last().unwrap_or('\0');
            word_before = if is_word { &source[pos..end] } else { "" };
        }
        if depth < 0 {
            break;
        }
        statement_start = depth == 0 && (ch == ';' || ch == '}');
        if ch == ';' && depth == 0 {
            boundaries.push(out.len());
        }
        pos = end;
    }

    if depth != 0 {
        return RewrittenDeclarations {
            source: source.to_string(),
            boundaries: vec![0],
            declaration_offsets: HashSet::new(),
            lexical: Vec::new(),
            variables: Vec::new(),
        };
    }
    if declaring_lexical.is_some() {
        out.push(')');
    }
    RewrittenDeclarations {
        source: out,
        boundaries,
        declaration_offsets,
        lexical,
        variables,
    }
}

/// Build the JavaScript probe expression matching upstream `cdp_repl.py::_declare`
/// to classify each candidate name as:
/// - `0`: undeclared (throws `ReferenceError`)
/// - `1`: declared in global lexical scope (resolves, absent from `globalThis`)
/// - `2`: resolves and present on `globalThis`
pub fn declaration_probe_expression(lexical: &[String], variables: &[String]) -> Option<String> {
    let names = unique_names(lexical, variables);
    if names.is_empty() {
        return None;
    }
    let probes: Vec<String> = names
        .iter()
        .map(|name| format!("[\"{name}\", () => {name}]"))
        .collect();
    Some(format!(
        "[{}].map(([name, read]) => {{ try {{ read(); }} catch (error) {{ return 0; }} return name in globalThis ? 2 : 1; }})",
        probes.join(", ")
    ))
}

/// Compute bulk and fallback single declaration statements from probe states.
///
/// Matches upstream `cdp_repl.py::_declare`: lexical names (`let`/`const`/`class`)
/// are declared with `let <name>;` (never `var`), keeping `window.name` and
/// `window.length` untouched.
pub fn declaration_statements(
    lexical: &[String],
    variables: &[String],
    states: &[i64],
) -> DeclarationPlan {
    let all_names = unique_names(lexical, variables);
    let state_of = |name: &str| -> Option<i64> {
        if states.len() != all_names.len() {
            return None;
        }
        all_names
            .iter()
            .position(|candidate| candidate == name)
            .map(|idx| states[idx])
    };
    let uniq_lexical = unique_slice(lexical);
    let uniq_variables = unique_slice(variables);

    let new_lexical: Vec<String> = uniq_lexical
        .iter()
        .filter(|name| state_of(name) == Some(0))
        .cloned()
        .collect();
    let new_variables: Vec<String> = uniq_variables
        .iter()
        .filter(|name| matches!(state_of(name), Some(0) | Some(2)))
        .cloned()
        .collect();

    let single_lexical: Vec<String> = uniq_lexical
        .iter()
        .filter(|name| state_of(name) != Some(1))
        .map(|name| format!("let {name};"))
        .collect();
    let single_variables: Vec<String> = uniq_variables
        .iter()
        .filter(|name| state_of(name) != Some(1))
        .map(|name| format!("var {name};"))
        .collect();

    DeclarationPlan {
        bulk_lexical: if new_lexical.is_empty() {
            None
        } else {
            Some(format!("let {};", new_lexical.join(", ")))
        },
        bulk_variables: if new_variables.is_empty() {
            None
        } else {
            Some(format!("var {};", new_variables.join(", ")))
        },
        single_lexical,
        single_variables,
    }
}

fn wrap_top_level_await(source: &str) -> String {
    let rewritten = rewrite_declarations(source, true);
    let body = &rewritten.source;
    let mut wrapped = format!("(async () => {{{body}\n}})()");

    let start = rewritten
        .boundaries
        .len()
        .saturating_sub(LAST_STATEMENT_CANDIDATES);
    for &boundary in rewritten.boundaries[start..].iter().rev() {
        if boundary > body.len() || !body.is_char_boundary(boundary) {
            continue;
        }
        let head = &body[..boundary];
        let raw_tail = &body[boundary..];
        let trimmed_tail = raw_tail.trim_start();
        let tail = trimmed_tail.trim_end().trim_end_matches(';').trim_end();
        if tail.is_empty() {
            continue;
        }
        let tail_start = boundary + (raw_tail.len() - trimmed_tail.len());
        if rewritten.declaration_offsets.contains(&tail_start) {
            break;
        }
        if looks_like_returnable_expression(tail) {
            wrapped = format!("(async () => {{{head}\nreturn (\n{tail}\n)}})()");
            break;
        }
    }

    format!("(promise => (promise.catch(() => {{}}), promise))({wrapped})")
}

fn looks_like_returnable_expression(tail: &str) -> bool {
    let trimmed = tail.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(word_end) = match_word(trimmed, 0) {
        let word = &trimmed[..word_end];
        if STATEMENT_KEYWORDS.contains(&word) {
            return false;
        }
    }
    true
}

fn unique_slice(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

fn unique_names(lexical: &[String], variables: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in lexical.iter().chain(variables.iter()) {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn match_word(source: &str, start: usize) -> Option<usize> {
    let mut iter = source[start..].char_indices();
    let (_, first) = iter.next()?;
    if !is_word_char(first) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for (offset, ch) in iter {
        if !is_word_char(ch) {
            break;
        }
        end = start + offset + ch.len_utf8();
    }
    Some(end)
}

fn skip_ws(source: &str, mut pos: usize) -> usize {
    while pos < source.len() {
        let Some(ch) = source[pos..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn skip_ws_and_comments(source: &str, mut pos: usize) -> usize {
    while pos < source.len() {
        let Some(ch) = source[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            pos += ch.len_utf8();
        } else if source[pos..].starts_with("//") {
            pos = skip_line_comment(source, pos);
        } else if source[pos..].starts_with("/*") {
            pos = skip_block_comment(source, pos);
        } else {
            break;
        }
    }
    pos
}

fn skip_line_comment(source: &str, start: usize) -> usize {
    match source[start..].find('\n') {
        Some(rel) => start + rel,
        None => source.len(),
    }
}

fn skip_block_comment(source: &str, start: usize) -> usize {
    let body = start + 2;
    if body >= source.len() {
        return source.len();
    }
    match source[body..].find("*/") {
        Some(rel) => body + rel + 2,
        None => source.len(),
    }
}

fn skip_quoted(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let quote = bytes[start];
    let mut pos = start + 1;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == quote {
            return pos + 1;
        }
        if b == b'\\' {
            pos += 1;
            if pos < bytes.len() {
                let step = source[pos..].chars().next().map_or(1, char::len_utf8);
                pos += step;
            }
        } else {
            let step = source[pos..].chars().next().map_or(1, char::len_utf8);
            pos += step;
        }
    }
    source.len()
}

fn scan_template_segment(source: &str, start: usize) -> (usize, bool) {
    let bytes = source.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'`' {
            return (pos + 1, false);
        }
        if b == b'\\' {
            pos += 1;
            if pos < bytes.len() {
                let step = source[pos..].chars().next().map_or(1, char::len_utf8);
                pos += step;
            }
        } else if b == b'$' && bytes.get(pos + 1) == Some(&b'{') {
            return (pos + 2, true);
        } else {
            let step = source[pos..].chars().next().map_or(1, char::len_utf8);
            pos += step;
        }
    }
    (source.len(), false)
}

fn skip_template(source: &str, start: usize) -> usize {
    let mut pos = start + 1;
    loop {
        let (next, hit_sub) = scan_template_segment(source, pos);
        if !hit_sub {
            return next;
        }
        pos = skip_substitution(source, next);
    }
}

fn skip_substitution(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut pos = start;
    let mut depth: usize = 1;
    let mut previous = '{';
    let mut word_before = "";

    while pos < bytes.len() && depth > 0 {
        let ch = match source[pos..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if source[pos..].starts_with("//") {
            pos = skip_line_comment(source, pos);
            continue;
        }
        if source[pos..].starts_with("/*") {
            pos = skip_block_comment(source, pos);
            continue;
        }
        let end: usize;
        let mut is_regex = false;
        let mut is_word = false;
        if ch == '\'' || ch == '"' {
            end = skip_quoted(source, pos);
        } else if ch == '`' {
            end = skip_template(source, pos);
        } else if ch == '/'
            && (BEFORE_A_REGEX.contains(previous) || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            end = skip_regex(source, pos);
            is_regex = true;
        } else if let Some(word_end) = match_word(source, pos) {
            is_word = true;
            end = word_end;
        } else {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = depth.saturating_sub(1);
            }
            end = pos + ch.len_utf8();
            if ch.is_whitespace() {
                pos = end;
                continue;
            }
        }
        if is_regex {
            previous = 'r';
            word_before = "";
        } else {
            previous = source[..end].chars().last().unwrap_or('\0');
            word_before = if is_word { &source[pos..end] } else { "" };
        }
        pos = end;
    }
    pos
}

fn skip_regex(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut pos = start + 1;
    let mut in_class = false;
    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\n' {
            return (pos + 1).min(bytes.len());
        }
        if !in_class && b == b'/' {
            return pos + 1;
        }
        if b == b'\\' {
            pos += 1;
            if pos < bytes.len() && bytes[pos] != b'\n' {
                let step = source[pos..].chars().next().map_or(1, char::len_utf8);
                pos += step;
            }
        } else if b == b'[' {
            in_class = true;
            pos += 1;
        } else if b == b']' {
            in_class = false;
            pos += 1;
        } else {
            let step = source[pos..].chars().next().map_or(1, char::len_utf8);
            pos += step;
        }
    }
    source.len()
}

fn has_initializer(source: &str, start: usize) -> bool {
    let pos = skip_ws(source, start);
    let bytes = source.as_bytes();
    bytes.get(pos) == Some(&b'=') && bytes.get(pos + 1) != Some(&b'=')
}

fn is_pattern_start(source: &str, start: usize) -> bool {
    let pos = skip_ws(source, start);
    matches!(source.as_bytes().get(pos), Some(b'{') | Some(b'['))
}

fn match_declaration(source: &str, start: usize) -> Option<DeclarationMatch> {
    let word_end = match_word(source, start)?;
    let word = &source[start..word_end];
    match word {
        "let" | "const" | "var" => {
            let after = skip_ws_and_comments(source, word_end);
            let next_ch = source[after..].chars().next()?;
            if is_word_char(next_ch) || next_ch == '{' || next_ch == '[' {
                Some(DeclarationMatch::Variable {
                    is_var: word == "var",
                    keyword_end: word_end,
                })
            } else {
                None
            }
        }
        "class" => {
            let name_start = skip_ws(source, word_end);
            let name_end = match_word(source, name_start)?;
            Some(DeclarationMatch::Class {
                name: source[name_start..name_end].to_string(),
            })
        }
        "function" => {
            let mut cursor = skip_ws(source, word_end);
            if source.as_bytes().get(cursor) == Some(&b'*') {
                cursor = skip_ws(source, cursor + 1);
            }
            let name_end = match_word(source, cursor)?;
            Some(DeclarationMatch::Function {
                name: source[cursor..name_end].to_string(),
            })
        }
        "async" => {
            let fn_start = skip_ws(source, word_end);
            let fn_end = match_word(source, fn_start)?;
            if &source[fn_start..fn_end] != "function" {
                return None;
            }
            let mut cursor = skip_ws(source, fn_end);
            if source.as_bytes().get(cursor) == Some(&b'*') {
                cursor = skip_ws(source, cursor + 1);
            }
            let name_end = match_word(source, cursor)?;
            Some(DeclarationMatch::Function {
                name: source[cursor..name_end].to_string(),
            })
        }
        _ => None,
    }
}

fn find_matching_brace(source: &str, open_pos: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(open_pos) != Some(&b'{') {
        return None;
    }
    let mut pos = open_pos + 1;
    let mut depth: usize = 1;
    let mut previous = '{';
    let mut word_before = "";

    while pos < bytes.len() && depth > 0 {
        let ch = source[pos..].chars().next()?;
        if source[pos..].starts_with("//") {
            pos = skip_line_comment(source, pos);
            continue;
        }
        if source[pos..].starts_with("/*") {
            pos = skip_block_comment(source, pos);
            continue;
        }
        let end: usize;
        let mut is_regex = false;
        let mut is_word = false;
        if ch == '\'' || ch == '"' {
            end = skip_quoted(source, pos);
        } else if ch == '`' {
            end = skip_template(source, pos);
        } else if ch == '/'
            && (BEFORE_A_REGEX.contains(previous) || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            end = skip_regex(source, pos);
            is_regex = true;
        } else if let Some(word_end) = match_word(source, pos) {
            is_word = true;
            end = word_end;
        } else {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
            }
            end = pos + ch.len_utf8();
            if ch.is_whitespace() {
                pos = end;
                continue;
            }
        }
        if is_regex {
            previous = 'r';
            word_before = "";
        } else {
            previous = source[..end].chars().last().unwrap_or('\0');
            word_before = if is_word { &source[pos..end] } else { "" };
        }
        pos = end;
    }
    (depth == 0).then_some(pos)
}

fn find_matching_delim(source: &str, open_pos: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(open_pos) != Some(&open) {
        return None;
    }
    let mut pos = open_pos + 1;
    let mut depth: usize = 1;
    let mut previous = open as char;
    let mut word_before = "";

    while pos < bytes.len() && depth > 0 {
        let ch = source[pos..].chars().next()?;
        if source[pos..].starts_with("//") {
            pos = skip_line_comment(source, pos);
            continue;
        }
        if source[pos..].starts_with("/*") {
            pos = skip_block_comment(source, pos);
            continue;
        }
        let end: usize;
        let mut is_regex = false;
        let mut is_word = false;
        if ch == '\'' || ch == '"' {
            end = skip_quoted(source, pos);
        } else if ch == '`' {
            end = skip_template(source, pos);
        } else if ch == '/'
            && (BEFORE_A_REGEX.contains(previous) || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            end = skip_regex(source, pos);
            is_regex = true;
        } else if let Some(word_end) = match_word(source, pos) {
            is_word = true;
            end = word_end;
        } else {
            if ch as u32 == open as u32 {
                depth += 1;
            } else if ch as u32 == close as u32 {
                depth -= 1;
            }
            end = pos + ch.len_utf8();
            if ch.is_whitespace() {
                pos = end;
                continue;
            }
        }
        if is_regex {
            previous = 'r';
            word_before = "";
        } else {
            previous = source[..end].chars().last().unwrap_or('\0');
            word_before = if is_word { &source[pos..end] } else { "" };
        }
        pos = end;
    }
    (depth == 0).then_some(pos)
}

fn split_top_level_object_entries(inner: &str) -> Option<Vec<&str>> {
    let bytes = inner.as_bytes();
    let mut entries = Vec::new();
    let mut start = 0;
    let mut pos = 0;
    let mut depth: usize = 0;
    let mut previous = '\0';
    let mut word_before = "";

    while pos < bytes.len() {
        let ch = inner[pos..].chars().next()?;
        if inner[pos..].starts_with("//") {
            pos = skip_line_comment(inner, pos);
            continue;
        }
        if inner[pos..].starts_with("/*") {
            pos = skip_block_comment(inner, pos);
            continue;
        }
        let end: usize;
        let mut is_regex = false;
        let mut is_word = false;
        if ch == '\'' || ch == '"' {
            end = skip_quoted(inner, pos);
        } else if ch == '`' {
            end = skip_template(inner, pos);
        } else if ch == '/'
            && (previous == '\0'
                || BEFORE_A_REGEX.contains(previous)
                || KEYWORDS_BEFORE_A_REGEX.contains(&word_before))
        {
            end = skip_regex(inner, pos);
            is_regex = true;
        } else if let Some(word_end) = match_word(inner, pos) {
            is_word = true;
            end = word_end;
        } else {
            if ch == '(' || ch == '[' || ch == '{' {
                depth += 1;
            } else if ch == ')' || ch == ']' || ch == '}' {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            } else if depth == 0 && ch == ';' {
                return None;
            } else if depth == 0 && ch == ',' {
                let piece = trim_ws_and_comments(&inner[start..pos]);
                if piece.is_empty() {
                    return None;
                }
                entries.push(piece);
                start = pos + 1;
            }
            end = pos + ch.len_utf8();
            if ch.is_whitespace() {
                pos = end;
                continue;
            }
        }
        if is_regex {
            previous = 'r';
            word_before = "";
        } else {
            previous = inner[..end].chars().last().unwrap_or('\0');
            word_before = if is_word { &inner[pos..end] } else { "" };
        }
        pos = end;
    }
    if depth != 0 {
        return None;
    }
    let tail = trim_ws_and_comments(&inner[start..]);
    if !tail.is_empty() {
        entries.push(tail);
    }
    Some(entries)
}

fn trim_ws_and_comments(input: &str) -> &str {
    let start = skip_ws_and_comments(input, 0);
    let trimmed = input[start..].trim_end();
    if trimmed.is_empty() {
        return "";
    }
    // Also strip trailing block/line comments when finding effective end.
    let mut last_code_end = 0;
    let mut pos = 0;
    let bytes = trimmed.as_bytes();
    while pos < bytes.len() {
        if trimmed[pos..].starts_with("//") {
            pos = skip_line_comment(trimmed, pos);
            continue;
        }
        if trimmed[pos..].starts_with("/*") {
            pos = skip_block_comment(trimmed, pos);
            continue;
        }
        let ch = match trimmed[pos..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if ch == '\'' || ch == '"' {
            pos = skip_quoted(trimmed, pos);
            last_code_end = pos;
        } else if ch == '`' {
            pos = skip_template(trimmed, pos);
            last_code_end = pos;
        } else {
            pos += ch.len_utf8();
            if !ch.is_whitespace() {
                last_code_end = pos;
            }
        }
    }
    &trimmed[..last_code_end]
}

fn scan_property_key(entry: &str, start: usize) -> Option<usize> {
    let pos = skip_ws_and_comments(entry, start);
    let bytes = entry.as_bytes();
    let ch = entry[pos..].chars().next()?;
    if ch == '\'' || ch == '"' {
        Some(skip_quoted(entry, pos))
    } else if ch == '[' {
        find_matching_delim(entry, pos, b'[', b']')
    } else if bytes[pos].is_ascii_digit() || is_word_char(ch) {
        match_word(entry, pos)
    } else {
        None
    }
}

fn is_valid_object_entry(entry: &str) -> bool {
    let entry = trim_ws_and_comments(entry);
    if entry.is_empty() {
        return false;
    }
    // Spread property: `{ ...obj }`
    if let Some(after_spread) = entry.strip_prefix("...") {
        let rest = trim_ws_and_comments(after_spread);
        return !rest.is_empty();
    }

    // Key-value property: `<key> : <expr>`
    if let Some(key_end) = scan_property_key(entry, 0) {
        let after_key = skip_ws_and_comments(entry, key_end);
        if entry.as_bytes().get(after_key) == Some(&b':') {
            let value = trim_ws_and_comments(&entry[after_key + 1..]);
            if value.is_empty() {
                return false;
            }
            if let Some(word_end) = match_word(value, 0) {
                let first_word = &value[..word_end];
                if STATEMENT_KEYWORDS.contains(&first_word) {
                    return false;
                }
            }
            return true;
        }
    }

    // Method shorthand: `[async] [*] | [get|set] <key>(...) { ... }`
    let start = skip_ws_and_comments(entry, 0);
    let mut cursor = start;
    if let Some(word_end) = match_word(entry, cursor) {
        let word = &entry[cursor..word_end];
        if matches!(word, "async" | "get" | "set") {
            let next = skip_ws_and_comments(entry, word_end);
            let next_byte = entry.as_bytes().get(next).copied();
            if matches!(next_byte, Some(b'(')) {
                // `get()` / `set()` / `async()` itself is the method name.
            } else if next < entry.len() {
                cursor = next;
            }
        }
    }
    if entry.as_bytes().get(cursor) == Some(&b'*') {
        cursor = skip_ws_and_comments(entry, cursor + 1);
    }
    let has_modifier = cursor != start;
    if let Some(name_end) = scan_property_key(entry, cursor) {
        let name = &entry[cursor..name_end];
        if !has_modifier && CONTROL_KEYWORDS.contains(&name) {
            return false;
        }
        let after_name = skip_ws_and_comments(entry, name_end);
        if entry.as_bytes().get(after_name) == Some(&b'(') {
            if let Some(after_params) = find_matching_delim(entry, after_name, b'(', b')') {
                let body_start = skip_ws_and_comments(entry, after_params);
                if entry.as_bytes().get(body_start) == Some(&b'{') {
                    if let Some(body_end) = find_matching_brace(entry, body_start) {
                        return trim_ws_and_comments(&entry[body_end..]).is_empty();
                    }
                }
            }
            return false;
        }
    }

    // Shorthand property: `{ a }` (reject statement keywords like `{ debugger }`).
    if let Some(word_end) = match_word(entry, 0) {
        if word_end == entry.len() {
            let word = &entry[..word_end];
            return !NON_SHORTHAND_KEYWORDS.contains(&word)
                && !entry.as_bytes()[0].is_ascii_digit();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_literal_candidates_distinguish_literals_from_blocks() {
        assert!(is_object_literal_candidate("{}"));
        assert!(is_object_literal_candidate("{a: 1}"));
        assert!(is_object_literal_candidate("{ a: 1, b: \"x:y\" }"));
        assert!(is_object_literal_candidate("{ a: 1, }"));
        assert!(is_object_literal_candidate("{ ...obj, a: 1 }"));
        assert!(is_object_literal_candidate("{ [key]: value }"));
        assert!(is_object_literal_candidate("{ a: b ? 1 : 2 }"));
        assert!(is_object_literal_candidate("{ foo() { return 1; } }"));
        assert!(is_object_literal_candidate("{ async m() { await 1; } }"));
        assert!(is_object_literal_candidate("{ get x() { return 1; } }"));
        assert!(is_object_literal_candidate("{ a, b }"));

        assert!(!is_object_literal_candidate("{a: 1};"));
        assert!(!is_object_literal_candidate("{ let a = 1; }"));
        assert!(!is_object_literal_candidate("{ a: 1; b: 2 }"));
        assert!(!is_object_literal_candidate("{ if (x) { y(); } }"));
        assert!(!is_object_literal_candidate("{ a: if (x) y() }"));
        assert!(!is_object_literal_candidate("{ foo(); }"));
        assert!(!is_object_literal_candidate("{ foo() }"));
        assert!(!is_object_literal_candidate("{ a: 1 } + { b: 2 }"));
        assert!(!is_object_literal_candidate("const o = {a: 1}"));
        assert!(!is_object_literal_candidate("{ debugger }"));
        assert!(!is_object_literal_candidate("{ return 1 }"));

        assert_eq!(rewrite_console_expression("{a: 1}"), "({a: 1})");
    }

    #[test]
    fn top_level_await_ignores_strings_comments_regexes_and_nested_functions() {
        assert!(!has_top_level_await("const x = 'await foo'"));
        assert!(!has_top_level_await("const x = \"await foo\""));
        assert!(!has_top_level_await("// await foo\n1 + 2"));
        assert!(!has_top_level_await("/* await foo */ 1 + 2"));
        assert!(!has_top_level_await("const r = /await foo/g"));
        assert!(!has_top_level_await("const r = /}/; const x = 1;"));
        assert!(!has_top_level_await("obj.await"));
        assert!(!has_top_level_await("const o = { await: 1 }"));
        assert!(!has_top_level_await("const awaiter = 1"));
        assert!(!has_top_level_await(
            "async function f() { return await g(); }"
        ));
        assert!(!has_top_level_await("const f = async () => await g();"));
        assert!(!has_top_level_await(
            "const f = async () => { await g(); };"
        ));
        assert!(!has_top_level_await("const f = async () =>\n  await g();"));
        assert!(!has_top_level_await("items.map(async x => await x)"));
        assert!(!has_top_level_await("class C { async m() { await g(); } }"));
        assert!(!has_top_level_await(
            "const o = { async m() { await g(); } }"
        ));
        assert!(!has_top_level_await("const s = `${async () => await g()}`"));

        assert!(has_top_level_await("await fetch('/x')"));
        assert!(has_top_level_await("const data = await fetch('/x')"));
        assert!(has_top_level_await("if (await ok()) { 1 }"));
        assert!(has_top_level_await(
            "try { await x(); } catch (e) { await y(); }"
        ));
        assert!(has_top_level_await("const s = `val=${await getVal()}`"));
        assert!(has_top_level_await(
            "const s = `outer ${`inner=${await x}`}`"
        ));
        assert!(has_top_level_await(
            "const f = async () => await x\nawait y"
        ));
        assert!(has_top_level_await("const q = a / b; await c;"));
        assert!(has_top_level_await("const r = /[a/b]/; await c;"));
    }

    #[test]
    fn rewrites_top_level_await_preserving_last_expression_return() {
        let single = rewrite_console_expression("await fetch('/api')");
        assert!(single.contains("(async () => {"));
        assert!(single.contains("return (\nawait fetch('/api')\n)"));
        assert!(single.contains("promise.catch(() => {})"));

        let multi = rewrite_console_expression("let x = 1; await x + 2");
        assert!(multi.contains("void (x = 1);"));
        assert!(multi.contains("return (\nawait x + 2\n)"));

        let decl_only = rewrite_console_expression("let x = await foo()");
        assert!(decl_only.contains("void (x = await foo())"));
        assert!(!decl_only.contains("return ("));

        let stmt_only = rewrite_console_expression("if (true) { await foo(); }");
        assert!(stmt_only.contains("if (true) { await foo(); }"));
        assert!(!stmt_only.contains("return ("));

        let nested_fn = rewrite_console_expression("async function f() { return await g(); }");
        assert_eq!(nested_fn, "async function f() { return await g(); }");

        let awaited = rewrite_console_input("await Promise.resolve(\"ok-27.3\")");
        assert!(awaited.awaited);
        assert!(awaited.expression.contains("(async () => {"));
        assert!(awaited
            .expression
            .contains("return (\nawait Promise.resolve(\"ok-27.3\")\n)"));

        let awaited_obj = rewrite_console_input("{a: await Promise.resolve(1)}");
        assert!(awaited_obj.awaited);
        assert!(awaited_obj
            .expression
            .contains("({a: await Promise.resolve(1)})"));

        let plain_obj = rewrite_console_input("{a: 1}");
        assert!(!plain_obj.awaited);
        assert_eq!(plain_obj.expression, "({a: 1})");

        let sync_expr = rewrite_console_input("1 + 2");
        assert!(!sync_expr.awaited);
        assert_eq!(sync_expr.expression, "1 + 2");

        let nested_input = rewrite_console_input("async function f() { return await g(); }");
        assert!(!nested_input.awaited);
        assert_eq!(
            nested_input.expression,
            "async function f() { return await g(); }"
        );
    }

    #[test]
    fn rewrites_lexical_declarations_without_var_or_window_pollution() {
        let r1 = rewrite_declarations("let a = 1, b", false);
        assert_eq!(r1.source, "void (a = 1, b = undefined)");
        assert_eq!(r1.lexical, vec!["a", "b"]);
        assert!(r1.variables.is_empty());

        let r2 = rewrite_declarations("const c = 2;", false);
        assert_eq!(r2.source, "void (c = 2);");
        assert_eq!(r2.lexical, vec!["c"]);

        let r3 = rewrite_declarations("class Foo extends Bar { m() {} }", false);
        assert_eq!(r3.source, "void (Foo = class Foo extends Bar { m() {} });");
        assert_eq!(r3.lexical, vec!["Foo"]);

        // Redeclaring `let name = "x"` must keep `name` as a lexical `let`,
        // never `var name`, so `window.name` is never overwritten.
        let name_decl = rewrite_declarations(r#"let name = "x""#, false);
        assert_eq!(name_decl.source, r#"void (name = "x")"#);
        assert!(!name_decl.source.contains("var "));
        assert_eq!(name_decl.lexical, vec!["name"]);
        assert!(name_decl.variables.is_empty());

        let probe = declaration_probe_expression(&name_decl.lexical, &name_decl.variables)
            .expect("probe should be generated");
        assert!(probe.contains("[\"name\", () => name]"));
        let plan = declaration_statements(&name_decl.lexical, &name_decl.variables, &[0]);
        assert_eq!(plan.bulk_lexical.as_deref(), Some("let name;"));
        assert_eq!(plan.bulk_variables, None);
        assert_eq!(plan.single_lexical, vec!["let name;"]);
        assert!(plan.single_variables.is_empty());

        // Inside async wrapper, `var` and `function` are rewritten too.
        let async_var = rewrite_declarations("var v = 1; function f() { return 2; }", true);
        assert_eq!(
            async_var.source,
            "void (v = 1); void (f = function f() { return 2; });"
        );
        assert!(async_var.lexical.is_empty());
        assert_eq!(async_var.variables, vec!["v", "f"]);

        // Outside async wrapper, `var` and `function` stay untouched.
        let sync_var = rewrite_declarations("var v = 1; function f() { return 2; }", false);
        assert_eq!(sync_var.source, "var v = 1; function f() { return 2; }");
        assert!(sync_var.lexical.is_empty());
        assert!(sync_var.variables.is_empty());

        // Nested declarations inside blocks stay untouched.
        let nested = rewrite_declarations("if (true) { let x = 1; }", false);
        assert_eq!(nested.source, "if (true) { let x = 1; }");
        assert!(nested.lexical.is_empty());

        // Line continuation with `.` does not close the declaration early.
        let continued = rewrite_declarations("let s = 'hi'\n  .toUpperCase()", false);
        assert_eq!(continued.source, "void (s = 'hi'\n  .toUpperCase())");

        // Postfix `++` ends the statement so the following `let` is rewritten.
        let postfix_end = rewrite_declarations("let a = 1\na++\nlet b = 2", false);
        assert_eq!(postfix_end.lexical, vec!["a", "b"]);
        assert!(postfix_end.source.contains("void (a = 1\n);"));
        assert!(postfix_end.source.contains("void (b = 2)"));
    }

    #[test]
    fn scanner_handles_regex_division_and_nested_templates() {
        let regex_decl = rewrite_declarations("let r = /let x = 1/g; let y = 2", false);
        assert_eq!(regex_decl.lexical, vec!["r", "y"]);

        let div_decl = rewrite_declarations("let q = a / b / c; let z = 3", false);
        assert_eq!(div_decl.lexical, vec!["q", "z"]);

        let tpl = rewrite_declarations("let s = `a ${`${1}; let fake = 2`} b`; let ok = 1", false);
        assert_eq!(tpl.lexical, vec!["s", "ok"]);

        assert_eq!(rewrite_lexical_declarations("let k = 1"), "void (k = 1)");
        assert_eq!(rewrite_lexical_declarations("const k = 2"), "void (k = 2)");
        assert_eq!(
            rewrite_lexical_declarations("class C {}"),
            "void (C = class C {});"
        );
    }
}
