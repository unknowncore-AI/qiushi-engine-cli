"""Read SQLite message ownership without following the preceding body through overflow pages."""
from alembic import op
import sqlalchemy as sa


revision = "research_message_pages"
down_revision = "research_publications"
branch_labels = None
depends_on = None

NAME = "research_messages_session_seq"
ORDER = ["session_id", "seq"]
PAGE = ORDER + ["id", "actor", "kind", "step_id", "source_run_id"]


def replace(previous, target):
    db = op.get_bind()
    if db.dialect.name != "sqlite":
        return
    index = next((i for i in sa.inspect(db).get_indexes("research_messages") if i["name"] == NAME), None)
    if (not index or index["unique"] or index["column_names"] != previous
            or index.get("dialect_options", {}).get("sqlite_where") is not None):
        raise RuntimeError(f"Unexpected definition of {NAME}")
    op.drop_index(NAME, table_name="research_messages")
    op.create_index(NAME, "research_messages", target)


def upgrade():
    replace(ORDER, PAGE)


def downgrade():
    replace(PAGE, ORDER)
