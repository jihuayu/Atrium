-- D1 and PostgreSQL implement the same application Database contract. Keep
-- UTC TEXT timestamps stable across the migration, including session expiry.
CREATE FUNCTION datetime(value text) RETURNS text LANGUAGE plpgsql STABLE AS $$
BEGIN
    IF value <> 'now' THEN RAISE EXCEPTION 'unsupported datetime value'; END IF;
    RETURN to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS');
END $$;

CREATE FUNCTION datetime(value text, modifier text) RETURNS text LANGUAGE plpgsql STABLE AS $$
BEGIN
    IF value <> 'now' OR modifier !~ '^[+-]?[0-9]+ (seconds|minutes|hours|days)$' THEN
        RAISE EXCEPTION 'unsupported datetime modifier';
    END IF;
    RETURN to_char((CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + modifier::interval, 'YYYY-MM-DD HH24:MI:SS');
END $$;

CREATE FUNCTION strftime(pattern text, value text) RETURNS text LANGUAGE plpgsql STABLE AS $$
BEGIN
    IF pattern <> '%Y-%m-%dT%H:%M:%SZ' OR value <> 'now' THEN
        RAISE EXCEPTION 'unsupported strftime pattern';
    END IF;
    RETURN to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"');
END $$;

CREATE FUNCTION instr(haystack text, needle text) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$
    SELECT strpos(haystack, needle)::bigint
$$;
