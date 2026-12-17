-- The bootstrap administrator is the operator's own sign-in, so its Person is
-- human. Earlier bootstraps created that Person as an agent; correct the one
-- the receipt's account names now. Only an agent kind is changed, and no row
-- is removed.
UPDATE persons SET kind='human', updated_at=now()
 WHERE kind='agent'
   AND id IN (
     SELECT u.person_id FROM users u
       JOIN user_bootstrap b ON b.tenant_id=u.tenant_id AND b.user_id=u.id
      WHERE u.person_id IS NOT NULL
   );
