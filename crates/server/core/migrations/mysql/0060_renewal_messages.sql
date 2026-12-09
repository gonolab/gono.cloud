-- Subscription messages of auto-renewal: the MySQL twin of `../sqlite/0060_renewal_messages.sql`,
-- which explains the change.
--
-- MySQL 5.7 parses CHECK constraints but keeps none: there is none to change. MySQL 8.0.16 and
-- later enforce them; as migration 9 does, the message CHECK of each table is found by its
-- table and clause, where `information_schema.CHECK_CONSTRAINTS` exists (8.0.16 on), and
-- replaced by one with the longer list and a name of its own.
SET @gono_checks = (SELECT COUNT(*) FROM information_schema.TABLES
                    WHERE TABLE_SCHEMA = 'information_schema'
                      AND TABLE_NAME = 'CHECK_CONSTRAINTS') > 0;

-- mp_subscriptions: the message CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''mp_subscriptions''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`message` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE mp_subscriptions DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT mp_subscriptions_message CHECK (message IN (''device_added'', ',
           '''device_revoked'', ''services_enabled'', ''renewal_reminder'', ',
           '''renewal_charged'', ''renewal_failed'', ''renewal_price'', ''renewal_ended'', ',
           '''renewal_changed''))'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;

-- mp_messages: the message CHECK.
SET @gono_check = NULL;
SET @gono_find = IF(@gono_checks,
    'SELECT MIN(c.CONSTRAINT_NAME) INTO @gono_check
     FROM information_schema.CHECK_CONSTRAINTS c
     JOIN information_schema.TABLE_CONSTRAINTS t
       ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME
     WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.TABLE_NAME = ''mp_messages''
       AND t.CONSTRAINT_TYPE = ''CHECK'' AND c.CHECK_CLAUSE LIKE ''%`message` in%''',
    'DO 0');
PREPARE gono_statement FROM @gono_find;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
SET @gono_alter = IF(@gono_check IS NULL, 'DO 0',
    CONCAT('ALTER TABLE mp_messages DROP CHECK `', @gono_check, '`, ',
           'ADD CONSTRAINT mp_messages_message CHECK (message IN (''device_added'', ',
           '''device_revoked'', ''services_enabled'', ''renewal_reminder'', ',
           '''renewal_charged'', ''renewal_failed'', ''renewal_price'', ''renewal_ended'', ',
           '''renewal_changed''))'));
PREPARE gono_statement FROM @gono_alter;
EXECUTE gono_statement;
DEALLOCATE PREPARE gono_statement;
