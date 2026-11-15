CREATE TABLE catalog_conversion (
    profile_id bigint PRIMARY KEY REFERENCES profile (id),
    outcome text NOT NULL CHECK (outcome IN ('converted', 'unchanged', 'skipped')),
    reason text CHECK (reason IN ('name_clash', 'path_guard', 'invalid', 'tools_not_granted')),
    from_version integer NOT NULL,
    to_version integer,
    tools_dropped integer NOT NULL DEFAULT 0 CHECK (tools_dropped >= 0),
    converted_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT catalog_conversion_reason_iff_skipped
        CHECK ((outcome = 'skipped') = (reason IS NOT NULL)),
    CONSTRAINT catalog_conversion_to_version_iff_converted
        CHECK ((outcome = 'converted') = (to_version IS NOT NULL))
);

CREATE TABLE catalog_conversion_run (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    converted integer NOT NULL CHECK (converted >= 0),
    unchanged integer NOT NULL CHECK (unchanged >= 0),
    skipped integer NOT NULL CHECK (skipped >= 0),
    tools_dropped integer NOT NULL CHECK (tools_dropped >= 0),
    finished_at timestamptz NOT NULL DEFAULT now()
);
