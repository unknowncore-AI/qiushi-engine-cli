"""Retain the latest completed Progress attempt independently of its publication."""
from alembic import op
import sqlalchemy as sa


revision = "research_progress_head"
down_revision = "research_step_poll"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_progress_state", sa.Column("finished_job_id", sa.Text()))
    # Walk the session event index backwards only for owners with prior jobs.
    # A clock adjustment or a retry of older sources may reverse either timestamp
    # or through_event order. Completion receipts are committed in session order.
    job_id = ("CAST(data AS jsonb) ->> 'job_id'" if op.get_bind().dialect.name == "postgresql"
              else "json_extract(data,'$.job_id')")
    op.execute(f"""UPDATE research_progress_state SET finished_job_id=COALESCE(
        (SELECT {job_id} FROM research_events
         WHERE session_id=research_progress_state.session_id AND kind IN ('progress_published','progress_failed')
         ORDER BY seq DESC LIMIT 1), published_job_id)
        WHERE EXISTS (SELECT 1 FROM research_progress_jobs
                      WHERE session_id=research_progress_state.session_id AND state<>'running')""")


def downgrade():
    op.drop_column("research_progress_state", "finished_job_id")
