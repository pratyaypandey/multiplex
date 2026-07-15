//! Rules-first panel curation (spec Section 7.1, 10).
//!
//! The secretary does not generate arbitrary UI — it *selects and arranges* a
//! fixed panel catalog by salience. Curation is rules-first (diverged loss →
//! promote loss curves; new checkpoint → surface samples; sweep finished → show
//! comparison; pending approval → raise the console; new milestone → feed). A
//! debounced LLM salience pass can refine these scores on milestone events; that
//! is a clean seam layered on top, never per-frame.

use serde::Serialize;

/// The fixed catalog (spec Section 10). Curation only ever chooses among these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelKind {
    ApprovalConsole,
    MilestoneFeed,
    CampaignTimeline,
    RunCompare,
    LossCurves,
    SampleGallery,
}

/// A catalog panel with its bound data endpoint and current salience.
#[derive(Debug, Clone, Serialize)]
pub struct Panel {
    pub kind: PanelKind,
    pub title: String,
    pub endpoint: String,
    pub salience: f32,
}

/// The signals curation reads. Populated from SQLite counts + recent activity.
#[derive(Debug, Clone, Default)]
pub struct Signals {
    pub pending_approvals: usize,
    pub milestones: usize,
    pub ledger_entries: usize,
    /// Sweeps that have produced results (drives run_compare / loss_curves).
    pub sweeps: usize,
    /// Runs that dropped sample artifacts (drives sample_gallery).
    pub runs_with_samples: usize,
    /// A diverging run was detected (promotes loss_curves hard).
    pub diverging_run: bool,
    /// A fresh checkpoint arrived (promotes sample_gallery).
    pub fresh_checkpoint: bool,
}

fn panel(kind: PanelKind, title: &str, endpoint: &str, salience: f32) -> Panel {
    Panel {
        kind,
        title: title.into(),
        endpoint: endpoint.into(),
        salience: salience.clamp(0.0, 1.0),
    }
}

/// Rank the catalog by salience for the current signals. Highest first.
pub fn curate(s: &Signals) -> Vec<Panel> {
    let has = |n: usize| if n > 0 { 1.0 } else { 0.0 };

    let mut panels = vec![
        // Pending approvals dominate — the human is the bottleneck.
        panel(
            PanelKind::ApprovalConsole,
            "Approvals",
            "/api/approvals",
            if s.pending_approvals > 0 { 1.0 } else { 0.15 },
        ),
        // Milestones and the campaign timeline are the everyday-coding panels.
        panel(
            PanelKind::MilestoneFeed,
            "Milestones",
            "/api/milestones",
            0.55 + 0.3 * has(s.milestones),
        ),
        panel(
            PanelKind::CampaignTimeline,
            "Campaign timeline",
            "/api/ledger",
            0.5 + 0.3 * has(s.ledger_entries),
        ),
        // ML panels: promoted only by their signals (rules-first).
        panel(
            PanelKind::LossCurves,
            "Loss curves",
            "/api/metrics",
            if s.diverging_run {
                0.95
            } else {
                0.1 + 0.5 * has(s.sweeps)
            },
        ),
        panel(
            PanelKind::RunCompare,
            "Run comparison",
            "/api/runs",
            0.1 + 0.55 * has(s.sweeps),
        ),
        panel(
            PanelKind::SampleGallery,
            "Sample gallery",
            "/api/samples",
            if s.fresh_checkpoint {
                0.85
            } else {
                0.1 + 0.45 * has(s.runs_with_samples)
            },
        ),
    ];

    panels.sort_by(|a, b| b.salience.partial_cmp(&a.salience).unwrap_or(std::cmp::Ordering::Equal));
    panels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_approval_ranks_first() {
        let s = Signals {
            pending_approvals: 2,
            milestones: 5,
            ..Default::default()
        };
        assert_eq!(curate(&s)[0].kind, PanelKind::ApprovalConsole);
    }

    #[test]
    fn diverging_run_promotes_loss_curves() {
        let s = Signals {
            diverging_run: true,
            ..Default::default()
        };
        assert_eq!(curate(&s)[0].kind, PanelKind::LossCurves);
    }

    #[test]
    fn coding_project_favors_milestones_and_timeline() {
        // No approvals, no sweeps: milestone feed / timeline lead, ML panels sink.
        let s = Signals {
            milestones: 3,
            ledger_entries: 4,
            ..Default::default()
        };
        let ranked = curate(&s);
        assert!(matches!(
            ranked[0].kind,
            PanelKind::MilestoneFeed | PanelKind::CampaignTimeline
        ));
        // The ML panels (no sweeps/samples) sink to the bottom.
        assert!(matches!(
            ranked.last().unwrap().kind,
            PanelKind::LossCurves | PanelKind::RunCompare | PanelKind::SampleGallery
        ));
    }
}
