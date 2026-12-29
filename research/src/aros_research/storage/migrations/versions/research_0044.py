from alembic import op

revision = "research_0044"
down_revision = "research_0043"
branch_labels = None
depends_on = None


def upgrade():
    if "research_0042_poll" in op.get_context().get_current_heads():
        return
    # A handoff counts every Run in the Session. Its live status also
    # needs a direct lookup of just the unconsumed Runs.
    op.create_index("research_runs_session_consumed", "research_runs", ["session_id", "consumed"])


def downgrade():
    op.drop_index("research_runs_session_consumed", table_name="research_runs")
