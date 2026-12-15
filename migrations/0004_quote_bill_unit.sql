-- the currency unit a quote's bill sum is denominated in;
-- quotes stored before multi-currency support were all in sat
ALTER TABLE quote_quotes
    ADD COLUMN IF NOT EXISTS bill_unit VARCHAR(4) NOT NULL DEFAULT 'sat';
