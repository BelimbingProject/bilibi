ALTER TABLE base_custom_fields
 ADD COLUMN parent_field text,
 ADD CONSTRAINT base_custom_fields_parent_kind CHECK (
  parent_field IS NULL OR (kind IN ('choice', 'choices') AND picklist IS NOT NULL AND parent_field <> key)
 ),
 ADD CONSTRAINT base_custom_fields_parent_fk FOREIGN KEY (tenant_id, record_type, parent_field)
 REFERENCES base_custom_fields (tenant_id, record_type, key);
