//! 术语表：`~/会议记录/术语表.md`，固定 Markdown 表格。
//! 列：术语 | 常见误写 | 释义 | 来源（会议与日期）| 状态（confirmed / candidate）
use crate::revise::TermCandidate;
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Term {
    pub term: String,
    pub wrong: String,
    pub meaning: String,
    pub source: String,
    pub status: String,
}

const HEADER: &str = "| 术语 | 常见误写 | 释义 | 来源（会议与日期） | 状态 |\n|---|---|---|---|---|\n";

fn esc(s: &str) -> String {
    s.replace('|', "／").replace('\n', " ").trim().to_string()
}

impl Term {
    pub fn to_row(&self) -> String {
        format!(
            "| {} | {} | {} | {} | {} |\n",
            esc(&self.term),
            esc(&self.wrong),
            esc(&self.meaning),
            esc(&self.source),
            if self.status == "confirmed" {
                "confirmed"
            } else {
                "candidate"
            }
        )
    }
}

pub fn load(path: &Path) -> Vec<Term> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let mut terms = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if !l.starts_with('|') || l.starts_with("|---") || l.contains("术语") && l.contains("状态") {
            continue;
        }
        let cols: Vec<&str> = l
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim())
            .collect();
        if cols.len() < 5 || cols[0].is_empty() {
            continue;
        }
        terms.push(Term {
            term: cols[0].to_string(),
            wrong: cols[1].to_string(),
            meaning: cols[2].to_string(),
            source: cols[3].to_string(),
            status: if cols[4].eq_ignore_ascii_case("confirmed") {
                "confirmed".into()
            } else {
                "candidate".into()
            },
        });
    }
    terms
}

pub fn save(path: &Path, terms: &[Term]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut s = String::from("# 术语表\n\n");
    s.push_str(HEADER);
    for t in terms {
        s.push_str(&t.to_row());
    }
    std::fs::write(path, s)
}

/// 传给 `scribe_v3` 的 keyterms：取 confirmed 在前，其次 candidate，最多 1000 条。
pub fn keyterms(terms: &[Term]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in terms.iter().filter(|t| t.status == "confirmed") {
        if !out.contains(&t.term) {
            out.push(t.term.clone());
        }
    }
    for t in terms.iter().filter(|t| t.status != "confirmed") {
        if !out.contains(&t.term) {
            out.push(t.term.clone());
        }
    }
    out.truncate(1000);
    out
}

/// 合并 DeepSeek 抽出的术语候选：已存在则不重复，新条目以 candidate 入库。
pub fn merge_candidates(path: &Path, candidates: &[TermCandidate], source: &str) -> std::io::Result<usize> {
    let mut terms = load(path);
    let mut added = 0usize;
    for c in candidates {
        let term = c.term.trim();
        if term.chars().count() < 2 || term.chars().count() > 30 {
            continue;
        }
        if terms.iter().any(|t| t.term == term) {
            continue;
        }
        terms.push(Term {
            term: term.to_string(),
            wrong: c.wrong.join("、"),
            meaning: c.meaning.clone(),
            source: source.to_string(),
            status: "candidate".into(),
        });
        added += 1;
    }
    save(path, &terms)?;
    Ok(added)
}
