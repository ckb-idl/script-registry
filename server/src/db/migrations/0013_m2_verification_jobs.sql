CREATE TYPE verification_job_state AS ENUM (
    'queued',
    'running',
    'retry_wait',
    'succeeded',
    'failed',
    'dead_letter'
);

CREATE TYPE verification_attempt_state AS ENUM (
    'running',
    'succeeded',
    'poll_wait',
    'retry_wait',
    'failed',
    'dead_letter'
);

CREATE TABLE verification_jobs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    deployment_reference_id UUID NOT NULL UNIQUE
        REFERENCES deployment_references(id) ON DELETE RESTRICT,
    state verification_job_state NOT NULL DEFAULT 'queued',
    available_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    worker_id TEXT NULL CHECK (worker_id IS NULL OR char_length(worker_id) BETWEEN 1 AND 128),
    lease_token UUID NULL,
    lease_expires_at TIMESTAMPTZ NULL,
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    failed_attempts INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts >= 0),
    last_error_code TEXT NULL CHECK (last_error_code IS NULL OR char_length(last_error_code) BETWEEN 1 AND 128),
    last_error_message TEXT NULL CHECK (last_error_message IS NULL OR char_length(last_error_message) <= 4096),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    completed_at TIMESTAMPTZ NULL,
    CHECK ((state = 'running') = (lease_token IS NOT NULL AND lease_expires_at IS NOT NULL)),
    CHECK (state <> 'running' OR worker_id IS NOT NULL)
);

CREATE TABLE verification_job_attempts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    job_id UUID NOT NULL REFERENCES verification_jobs(id) ON DELETE RESTRICT,
    attempt_number INTEGER NOT NULL CHECK (attempt_number > 0),
    state verification_attempt_state NOT NULL,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ NULL,
    outcome_code TEXT NULL CHECK (outcome_code IS NULL OR char_length(outcome_code) BETWEEN 1 AND 128),
    error_message TEXT NULL CHECK (error_message IS NULL OR char_length(error_message) <= 4096),
    UNIQUE (job_id, attempt_number),
    CHECK (finished_at IS NULL OR finished_at >= started_at)
);

CREATE INDEX verification_jobs_claim_idx
    ON verification_jobs (available_at, id)
    WHERE state IN ('queued', 'retry_wait');

CREATE INDEX verification_jobs_expired_lease_idx
    ON verification_jobs (lease_expires_at)
    WHERE state = 'running';

CREATE INDEX verification_job_attempts_job_idx
    ON verification_job_attempts (job_id, attempt_number DESC);

-- Deployments resolved by the M2 lifecycle migration predate this job table.
-- Enqueue each resolvable deployment exactly once so the worker can establish
-- its initial evidence; unresolved legacy references remain out of scope.
INSERT INTO verification_jobs (deployment_reference_id)
SELECT id
FROM deployment_references
WHERE executable_artifact_id IS NOT NULL
ON CONFLICT (deployment_reference_id) DO NOTHING;
