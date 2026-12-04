-- A counter per service that goes up whenever anything resolve depends on
-- changes: variations, variants, overrides, context parameters. The API keeps
-- each service's configuration in memory and reloads it only when this
-- number differs from the one it loaded with. Triggers keep it right for
-- every writer: the dashboard, the management API, MCP and other processes.
ALTER TABLE services ADD COLUMN config_version INTEGER NOT NULL DEFAULT 0;

CREATE TRIGGER variations_config_insert AFTER INSERT ON variations BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = NEW.service_id;
END;
CREATE TRIGGER variations_config_update AFTER UPDATE ON variations BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id IN (OLD.service_id, NEW.service_id);
END;
CREATE TRIGGER variations_config_delete AFTER DELETE ON variations BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = OLD.service_id;
END;

CREATE TRIGGER variants_config_insert AFTER INSERT ON variants BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id = (SELECT service_id FROM variations WHERE id = NEW.variation_id);
END;
CREATE TRIGGER variants_config_update AFTER UPDATE ON variants BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id IN (SELECT service_id FROM variations WHERE id IN (OLD.variation_id, NEW.variation_id));
END;
CREATE TRIGGER variants_config_delete AFTER DELETE ON variants BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id = (SELECT service_id FROM variations WHERE id = OLD.variation_id);
END;

CREATE TRIGGER overrides_config_insert AFTER INSERT ON overrides BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id = (SELECT service_id FROM variations WHERE id = NEW.variation_id);
END;
CREATE TRIGGER overrides_config_update AFTER UPDATE ON overrides BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id IN (SELECT service_id FROM variations WHERE id IN (OLD.variation_id, NEW.variation_id));
END;
CREATE TRIGGER overrides_config_delete AFTER DELETE ON overrides BEGIN
    UPDATE services SET config_version = config_version + 1
    WHERE id = (SELECT service_id FROM variations WHERE id = OLD.variation_id);
END;

CREATE TRIGGER context_params_config_insert AFTER INSERT ON context_params BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = NEW.service_id;
END;
CREATE TRIGGER context_params_config_update AFTER UPDATE ON context_params BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id IN (OLD.service_id, NEW.service_id);
END;
CREATE TRIGGER context_params_config_delete AFTER DELETE ON context_params BEGIN
    UPDATE services SET config_version = config_version + 1 WHERE id = OLD.service_id;
END;
