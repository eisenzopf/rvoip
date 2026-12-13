CREATE TABLE IF NOT EXISTS scim_groups (
    provider_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    external_id TEXT,
    display_name TEXT NOT NULL,
    schemas_json TEXT NOT NULL DEFAULT '[]',
    members_json TEXT NOT NULL DEFAULT '[]',
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (provider_id, group_id)
);

CREATE INDEX IF NOT EXISTS idx_scim_groups_provider_display_name
    ON scim_groups(provider_id, display_name);
