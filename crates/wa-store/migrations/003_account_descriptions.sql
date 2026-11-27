-- 003_account_descriptions: an owner-written note on what each account is for.

-- NULL means no description. The daemon trims and checks the text; the
-- database refuses anything empty or over 280 characters as well.
ALTER TABLE accounts ADD COLUMN description TEXT
    CHECK (description IS NULL OR length(description) BETWEEN 1 AND 280);
