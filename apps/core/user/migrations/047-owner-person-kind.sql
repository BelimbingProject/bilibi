-- The bootstrap administrator is the operator's own sign-in, so its Person is
-- human. Earlier bootstraps created that Person as an agent; correct the one
-- the receipt's account names now, in its own tenant. The protected platform
-- identity is never touched, and no row is removed.
UPDATE persons p SET kind='human', updated_at=now()
 WHERE p.kind='agent'
   AND p.system_key IS NULL
   AND EXISTS (
     SELECT 1 FROM users u
       JOIN user_bootstrap b ON b.tenant_id=u.tenant_id AND b.user_id=u.id
      WHERE u.tenant_id=p.tenant_id AND u.person_id=p.id
   );
