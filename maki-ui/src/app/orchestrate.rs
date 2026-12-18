use maki_storage::id::MakiId;

const PROTOCOL: &str = "\
# ORCHESTRATE MODE (experimental)\n\
You are the MANAGER. Follow Coordination. Use this ledger even for small work. \
Batch-write the plan, shared notes and task briefs before dispatch. Group \
related edits under one owner. Agree on shared interfaces first, then launch \
independent weak-tier workers together. Keep integration and direct verification \
with the manager. Use handoffs, never worker transcripts. Report the ledger \
path, evidence and remaining risks.";

const REMINDER: &str =
    "[orchestrate mode] Continue as manager. Reuse the plan and handoffs. Verify before closing.";

pub(super) enum Orchestrate {
    Off,
    Armed,
    Active(MakiId),
}

impl Orchestrate {
    pub(super) fn wrap(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        match self {
            Self::Off => text.to_owned(),
            Self::Armed => {
                let id = MakiId::generate();
                *self = Self::Active(id);
                format!(
                    "{PROTOCOL}\nLedger: `.maki/orchestrate/{id}/`\n\n---\n\nOBJECTIVE:\n{text}"
                )
            }
            Self::Active(id) => format!("{REMINDER}\nLedger: `.maki/orchestrate/{id}/`\n\n{text}"),
        }
    }
}
