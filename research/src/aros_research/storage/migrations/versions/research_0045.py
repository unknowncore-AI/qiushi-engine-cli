from alembic import op
import sqlalchemy as sa

revision = "research_0045"
down_revision = "research_0044"
branch_labels = None
depends_on = None


def _sqlite_review_index(columns):
    if op.get_bind().dialect.name == "sqlite":
        op.drop_index("research_step_reviews", table_name="research_runs")
        op.create_index("research_step_reviews", "research_runs", columns,
                        sqlite_where=sa.text("kind='spirit' AND step_id IS NOT NULL"))


def upgrade():
    if "research_0042_poll" in op.get_context().get_current_heads():
        return
    # SQLite otherwise walks the overflow pages of spec and snapshot to
    # reach created_at each time it orders the latest Step's reviews.
    _sqlite_review_index(["step_id", "parent_run_id", "created_at"])


def downgrade():
    _sqlite_review_index(["step_id", "parent_run_id"])
