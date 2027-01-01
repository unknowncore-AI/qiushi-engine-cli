"""Locate delegated Runs by Step and parent without reading their snapshots."""
from alembic import op


revision = "research_run_pages"
down_revision = "research_0046"
branch_labels = None
depends_on = None


def upgrade():
    columns = ["session_id", "step_id", "parent_run_id"]
    if op.get_bind().dialect.name == "sqlite":
        # The time and status follow large payloads on SQLite overflow pages.
        # Keep page counts and ordering on scalar fields in the index.
        columns.extend(["created_at", "id", "status", "kind", "actor"])
    op.create_index("research_run_family", "research_runs", columns)


def downgrade():
    op.drop_index("research_run_family", table_name="research_runs")
