"""Poll Steps and Progress without walking checkpoint and request bodies."""
from alembic import op


revision = "research_step_poll"
down_revision = "research_token_totals"
branch_labels = None
depends_on = None


def upgrade():
    if op.get_bind().dialect.name == "sqlite":
        # Capture needs the committed IDs. Handoff must also see a later
        # unfinished Step in the current Loop before it can reuse a review.
        op.create_index("research_step_poll", "research_steps",
                        ["session_id", "ordinal", "status", "loop_id", "id"])
    op.create_index("research_progress_order", "research_progress_jobs", ["session_id", "created_at", "id"])


def downgrade():
    op.drop_index("research_progress_order", table_name="research_progress_jobs")
    if op.get_bind().dialect.name == "sqlite":
        op.drop_index("research_step_poll", table_name="research_steps")
