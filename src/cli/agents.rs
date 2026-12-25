//! `mmrc agents`: the guide for coding agents.

/// The guide (`docs/agents.md`): what mmrc does, what each notice means and what to do,
/// the rules, and `mmrc status --here`.
pub const GUIDE: &str = include_str!("../../docs/agents.md");

pub(super) fn agents() -> anyhow::Result<i32> {
    print!("{GUIDE}");
    Ok(0)
}
