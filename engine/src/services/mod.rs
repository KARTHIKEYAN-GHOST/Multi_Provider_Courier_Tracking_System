//! Business logic.

/// The logins a repair task `t` (`$1`) may be given: the platform's own; for a new courier,
/// the adding organization's; for a repair, that of an organization whose lookups failed with
/// the broken adapter in the `$2` hours before the task (bug fixes 2, item 10). Rows `p`
/// (the courier) and `c` (the login). Shared by `repairs::claim` and
/// `credentials::login_for_repair` (bug fixes 6a).
/// With `link`, also a held link-only row (`link_for_repair` only: a link is no login).
macro_rules! repair_logins {
    () => {
        repair_logins!("false")
    };
    (link) => {
        repair_logins!("c.link_only")
    };
    ($held_too:literal) => {
        concat!("  FROM repair_tasks t
           JOIN providers p ON p.id = COALESCE((SELECT a.provider_id FROM adapters a WHERE a.key = t.adapter_key),
                                               (SELECT q.id FROM providers q WHERE q.code = t.adapter_key))
           JOIN provider_credentials c ON c.provider_id = p.id AND c.revoked_at IS NULL
                                       AND c.refused_at IS NULL AND (c.held_at IS NULL OR ", $held_too, ")
          WHERE t.id = $1
            -- A general task the AI built asks its user to sign in; a login its
            -- organization stored is for its runs, not for the repair (DAF Phase 18).
            AND (p.kind <> 'task' OR p.requires_credential)
            AND (c.organization_id IS NULL
                 OR (t.kind = 'new_provider' AND c.organization_id = p.added_by_organization)
                 OR (t.kind = 'repair' AND ('org:' || c.organization_id::text) IN (
                        SELECT s.access_scope FROM adapter_failure_samples f
                          JOIN tracking_jobs j ON j.id = f.job_id
                          JOIN shipments s ON s.id = j.shipment_id
                         WHERE f.adapter_key = t.adapter_key
                           AND f.created_at <= t.created_at
                           AND f.created_at > t.created_at - make_interval(hours => $2))))")
    };
}

/// Whether a requester's secret held for courier `p` may be released to its site for the
/// organization `$org` (Phase 9, P2): a platform admin approved the site; the organization
/// itself added the courier with that address; or the system chose the site and a public
/// lookup of a requester's own number proved it (`site_secret_safe` no longer counts: its
/// signals can be faked by whoever runs the site, review of Phase 9). Nobody is asked:
/// otherwise the secret stays held and is never sent.
macro_rules! site_trusted {
    ($org:literal) => {
        concat!(
            "(p.site_approved_by = 'admin'
              OR (p.site_approved_by = 'adder' AND p.added_by_organization = ",
            $org,
            ")
              OR (p.site_approved_by = 'auto' AND p.site_proven_at IS NOT NULL))"
        )
    };
}

/// The access scope of the shipments looked up with login `c`: `public` for the platform's,
/// `org:<id>` for an organization's (as `db::providers::scope_for` writes it).
macro_rules! login_scope {
    () => {
        "(CASE WHEN c.organization_id IS NULL THEN 'public'
               ELSE 'org:' || c.organization_id::text END)"
    };
}

pub mod alerts;
pub mod answers;
pub mod api_keys;
pub mod background;
pub mod breaker;
pub mod charter;
pub mod close_attempt;
pub mod credentials;
pub mod crypto;
pub mod dead_letter;
pub mod deliveries;
pub mod discovery;
pub mod dispatch;
pub mod events;
pub mod files;
pub mod handoffs;
pub mod health;
pub mod holds;
pub mod intake;
pub mod interventions;
pub mod journal;
pub mod kill_switch;
pub mod lifecycle;
pub mod mail;
pub mod mapping_proposals;
pub mod mappings;
pub mod onboarding;
pub mod people;
pub mod polling;
pub mod preflight;
pub mod psl;
pub mod reaper;
pub mod repairs;
pub mod retention;
pub mod retry_scheduler;
pub mod schedules;
pub mod secrets;
pub mod spend;
pub mod task_requests;
pub mod tasks;
pub mod transport;
pub mod verification;
pub mod webhooks;
pub mod worker_tokens;
