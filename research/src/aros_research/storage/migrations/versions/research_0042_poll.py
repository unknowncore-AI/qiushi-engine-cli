"""Index run consumption by session and review history by step."""
from alembic import op
import sqlalchemy as sa

revision = "research_0042_poll"
down_revision = "research_0041"
branch_labels = None
depends_on = None


def upgrade():
    op.create_index("research_runs_session_consumed", "research_runs", ["session_id", "consumed"])
    reviews = sa.text("kind='spirit' AND step_id IS NOT NULL")
    op.create_index("research_step_reviews", "research_runs", ["step_id", "parent_run_id", "created_at", "id"],
                    sqlite_where=reviews, postgresql_where=reviews)


def downgrade():
    op.drop_index("research_step_reviews", table_name="research_runs")
    op.drop_index("research_runs_session_consumed", table_name="research_runs")
