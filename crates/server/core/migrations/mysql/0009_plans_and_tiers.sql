-- Plans and tiers from the configuration: the MySQL twin of `../sqlite/0009_plans_and_tiers.sql`,
-- which explains the changes.
--
-- MySQL 5.7 parses CHECK constraints but keeps none: there is none to drop. MySQL 8.0.16 and
-- later enforce them and named them `<table>_chk_<n>` in migrations 4 to 8; as migration 7 does,
-- each CHECK to go is found by its table and clause, where `information_schema.CHECK_CONSTRAINTS`
-- exists (8.0.16 on), and dropped; the plan's new CHECK gets a name of its own.
SET @gono_checks = (SELECT COUNT(*) FROM information_schema.TABLES
                    WHERE TABLE_SCHEMA = 'information_schema'
                      AND TABLE_NAME = 'CHECK_CONSTRAINTS') > 0;

-- entitlements: the plan CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''entitlements''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`plan` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE entitlements DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT entitlements_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32)'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- entitlement_grants: the plan CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''entitlement_grants''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`plan` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE entitlement_grants DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT entitlement_grants_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32)'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- entitlement_grants: the source CHECK; the column's 16 characters bound it.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''entitlement_grants''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`source` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE entitlement_grants DROP CHECK `', @gono_check, '`'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- code_batches: the plan CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''code_batches''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`plan` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE code_batches DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT code_batches_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32)'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- price_locks: the plan CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''price_locks''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`plan` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE price_locks DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT price_locks_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32)'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- orders: the CHECK of 16 characters.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''orders''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%length(`plan`)%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE orders DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT orders_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32)'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

SET @gono_checks = NULL, @gono_check = NULL, @gono_find = NULL, @gono_alter = NULL;

-- Plans of 32 characters, and the tier of the latest grant and of each grant.
ALTER TABLE entitlements
    MODIFY plan VARCHAR(32) NOT NULL,
    ADD COLUMN tier VARCHAR(32) NOT NULL DEFAULT 'default' AFTER plan;
ALTER TABLE entitlement_grants
    MODIFY plan VARCHAR(32) NOT NULL,
    ADD COLUMN tier VARCHAR(32) NOT NULL DEFAULT 'default' AFTER plan;
ALTER TABLE code_batches MODIFY plan VARCHAR(32) NOT NULL;
ALTER TABLE orders MODIFY plan VARCHAR(32) NOT NULL;

-- An offer price per currency. The new key starts with `user_id`, which its foreign key needs.
ALTER TABLE price_locks
    MODIFY plan VARCHAR(32) NOT NULL,
    DROP PRIMARY KEY,
    ADD PRIMARY KEY (user_id, product, plan, currency);
