-- Personal saved views (#1651): any signed-in user can save a list view for
-- themselves ("Only me") without holding grid.views.share. Personal views keep
-- their own per-owner name uniqueness on each page, separate from shared views.
ALTER TABLE base_grid_shared_views
 ADD COLUMN personal boolean NOT NULL DEFAULT false,
 ADD CONSTRAINT base_grid_shared_views_personal_check CHECK (NOT (personal AND shared_with_everyone));

DROP INDEX base_grid_shared_views_name_idx;

CREATE UNIQUE INDEX base_grid_shared_views_shared_name_idx
 ON base_grid_shared_views (tenant_id, page, lower(name))
 WHERE NOT personal;

CREATE UNIQUE INDEX base_grid_shared_views_personal_name_idx
 ON base_grid_shared_views (tenant_id, owner_id, page, lower(name))
 WHERE personal;
