-- all tickets that are not yet released
CREATE VIEW active AS
    SELECT * FROM tickets
    WHERE
        released_lock_at IS NULL;

-- all tickets at the front of any queue, but not yet acquired
CREATE VIEW wavefront AS
    SELECT * FROM (
        SELECT *,
            ROW_NUMBER() OVER (
                PARTITION BY machine_id
                ORDER BY priority DESC, job_id ASC
            ) row_num
        FROM active
    )
    WHERE row_num = 1
    AND acquired_lock_at IS NULL;
