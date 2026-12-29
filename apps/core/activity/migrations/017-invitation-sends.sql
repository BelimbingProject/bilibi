ALTER TABLE core_activity_guests ADD COLUMN invite_sent_email text;

CREATE TABLE core_activity_invitation_sends (
    id              bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id       bigint NOT NULL REFERENCES tenants(id),
    activity_id     bigint NOT NULL,
    sender_user_id  bigint NOT NULL,
    requested_at    timestamptz NOT NULL DEFAULT now(),
    subject         text NOT NULL,
    body            text NOT NULL,
    reply_to_name   text,
    reply_to_email  text,
    join_url        text,
    when_text       text NOT NULL,
    fingerprint     text NOT NULL,
    FOREIGN KEY (tenant_id, activity_id) REFERENCES core_activities(tenant_id, id) ON DELETE CASCADE
);

CREATE INDEX core_activity_invitation_sends_activity_idx
    ON core_activity_invitation_sends (tenant_id, activity_id, requested_at DESC, id DESC);

CREATE TABLE core_activity_invitation_attempts (
    id               bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id        bigint NOT NULL REFERENCES tenants(id),
    send_id          bigint NOT NULL REFERENCES core_activity_invitation_sends(id) ON DELETE CASCADE,
    activity_id      bigint NOT NULL,
    guest_id         bigint NOT NULL,
    channel          text NOT NULL CHECK (channel IN ('email', 'bell')),
    target_user_id   bigint,
    target_person_id bigint,
    target_email     text,
    fingerprint      text NOT NULL,
    status           text NOT NULL CHECK (status IN ('queued', 'unconfirmed', 'sent', 'skipped', 'failed', 'bounced')),
    reason           text,
    message_id       text,
    attempted_at     timestamptz,
    settled_at       timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, send_id, guest_id)
);

CREATE INDEX core_activity_invitation_attempts_guest_idx
    ON core_activity_invitation_attempts (tenant_id, activity_id, guest_id, id DESC);

CREATE INDEX core_activity_invitation_attempts_message_idx
    ON core_activity_invitation_attempts (tenant_id, message_id)
    WHERE message_id IS NOT NULL;
