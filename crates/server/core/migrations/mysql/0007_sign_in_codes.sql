-- Sign-in methods of phase 5: the MySQL twin of `../sqlite/0007_sign_in_codes.sql`, which
-- explains the changes.

-- `users.created_via` admits the sign-ups of every method of the phase. MySQL 5.7 parses CHECK
-- constraints but keeps none (see `0001_initial.sql`): there is nothing to change. MySQL 8.0.16
-- and later enforce them, and named the CHECK of `created_via` `users_chk_<n>` in migration 1;
-- it is found by its clause, dropped and replaced by one with a name of its own. The table
-- `information_schema.CHECK_CONSTRAINTS` exists only from 8.0.16 on, so the query that reads it
-- is prepared only where it exists.
SET @gono_check = NULL;
SET @gono_find = IF(
    (SELECT COUNT(*) FROM information_schema.TABLES
     WHERE TABLE_SCHEMA = 'information_schema' AND TABLE_NAME = 'CHECK_CONSTRAINTS') > 0,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''users''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%created_via%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(
    @gono_check IS NULL,
    'DO 0',
    CONCAT('ALTER TABLE users DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT users_created_via CHECK (created_via IN (''admin'', ''cli'', ',
           '''wechat'', ''google'', ''github'', ''email'', ''phone'', ''huawei'', ''apple''))'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_check = NULL, @gono_find = NULL, @gono_alter = NULL;

CREATE TABLE sign_in_codes (
    id             BIGINT       NOT NULL PRIMARY KEY,
    channel        VARCHAR(8)   NOT NULL,
    -- VARCHAR as `users.email`: addresses are stored without spaces, so `utf8mb4_bin` compares
    -- them byte for byte.
    address        VARCHAR(254) NOT NULL,
    code_hash      BINARY(32)   NOT NULL,
    client_binding BINARY(32)   NOT NULL,
    client_net     VARCHAR(64)  NOT NULL,
    created_at     BIGINT       NOT NULL,
    expires_at     BIGINT       NOT NULL,
    attempts       BIGINT       NOT NULL DEFAULT 0,
    CHECK (channel IN ('email', 'phone')),
    CHECK (LENGTH(address) BETWEEN 3 AND 254),
    CHECK (LENGTH(code_hash) = 32),
    CHECK (LENGTH(client_binding) = 32),
    CHECK (LENGTH(client_net) BETWEEN 1 AND 64),
    CHECK (attempts >= 0),
    INDEX sign_in_codes_address (channel, address, created_at),
    INDEX sign_in_codes_net (client_net, created_at),
    INDEX sign_in_codes_created_at (created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('sign_in_codes', 0);
