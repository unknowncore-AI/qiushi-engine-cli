"""Recheck token totals and Run ownership without traversing SQLite payloads."""
from alembic import op


revision = "research_token_totals"
down_revision = "research_message_pages"
branch_labels = None
depends_on = None


FAMILY = ["session_id", "step_id", "parent_run_id", "created_at", "id", "status", "kind", "actor"]
ADMISSION = FAMILY + ["revision", "consumed"]


def replace_family(previous, target):
    db = op.get_bind()
    columns = [row[2] for row in db.exec_driver_sql("PRAGMA index_info(research_run_family)")]
    if columns != previous:
        raise RuntimeError("Unexpected definition of research_run_family")
    op.drop_index("research_run_family", table_name="research_runs")
    op.create_index("research_run_family", "research_runs", target)


def upgrade():
    if op.get_bind().dialect.name == "sqlite":
        replace_family(FAMILY, ADMISSION)
        op.execute("""CREATE INDEX research_token_totals ON research_runs(session_id,
            COALESCE(json_extract(usage,'$.known_total_tokens'),json_extract(usage,'$.total_tokens')))
            WHERE usage IS NOT NULL""")


def downgrade():
    if op.get_bind().dialect.name == "sqlite":
        replace_family(ADMISSION, FAMILY)
        op.drop_index("research_token_totals", table_name="research_runs")
