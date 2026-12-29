from alembic import op
import sqlalchemy as sa

revision = "research_0043"
down_revision = "research_0042"
branch_labels = None
depends_on = None


def upgrade():
    if "research_0042_poll" in op.get_context().get_current_heads():
        return
    reviews = sa.text("kind='spirit' AND step_id IS NOT NULL")
    op.create_index("research_step_reviews", "research_runs", ["step_id", "parent_run_id"],
                    sqlite_where=reviews, postgresql_where=reviews)


def downgrade():
    op.drop_index("research_step_reviews", table_name="research_runs")
