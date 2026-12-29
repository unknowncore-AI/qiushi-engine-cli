from alembic import op

revision = "research_0042"
down_revision = "research_0041"
branch_labels = None
depends_on = None


def upgrade():
    op.create_index("research_context_run_seq", "research_context_requests", ["run_id", "seq"])


def downgrade():
    op.drop_index("research_context_run_seq", table_name="research_context_requests")
