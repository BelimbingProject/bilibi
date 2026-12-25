-- Where a person also gets their notifications, besides the bell: one row per
-- channel they turned on. A channel is a module's (`email` here, a messaging
-- app's in an Extension), so its key is text and a choice outlives the module.
-- failed_at is set when the last delivery through it was given up.
CREATE TABLE user_notification_channels (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 tenant_id bigint NOT NULL,
 user_id bigint NOT NULL,
 channel text NOT NULL CHECK (channel ~ '^[a-z][a-z0-9_-]{0,63}$'),
 chosen_at timestamptz NOT NULL DEFAULT now(),
 failed_at timestamptz,
 UNIQUE(tenant_id,user_id,channel),
 FOREIGN KEY(tenant_id,user_id) REFERENCES users(tenant_id,id) ON DELETE CASCADE
);
