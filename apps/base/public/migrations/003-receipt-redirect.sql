-- The external thank-you a receipt's first answer sent the visitor to, so a
-- later copy of its ticket goes there too. NULL stayed on this site.
ALTER TABLE public_receipts ADD COLUMN redirect_to text;
