"""Join the two published Research histories without rewriting their data."""
from alembic import op
import sqlalchemy as sa

revision = "research_0046"
down_revision = ("research_0045", "research_0042_poll")
branch_labels = None
depends_on = None


def upgrade():
    db = op.get_bind()
    indexes = {i["name"]: i for i in sa.inspect(db).get_indexes("research_runs")}

    def columns(name, predicate=None):
        index = indexes.get(name)
        if index and not index["unique"]:
            where = index.get("dialect_options", {}).get(f"{db.dialect.name}_where")
            if (str(where) if where is not None else None) == predicate:
                return index["column_names"]
        raise RuntimeError(f"Missing or unexpected definition of {name}")

    if columns("research_runs_session_consumed") != ["session_id", "consumed"]:
        raise RuntimeError("Unexpected columns in research_runs_session_consumed")

    reviews = sa.text("kind='spirit' AND step_id IS NOT NULL")
    key = ["step_id", "parent_run_id"]
    sqlite = db.dialect.name == "sqlite"
    target = key + ["created_at"] if sqlite else key
    # PostgreSQL reflects the parsed predicate, including the text cast.
    predicate = str(reviews) if sqlite else "((kind = 'spirit'::text) AND (step_id IS NOT NULL))"
    current = columns("research_step_reviews", predicate)
    if current == target:
        return
    # The poll branch can be applied between 0043 and 0045. In that
    # case SQLite still has the original two-column review index.
    if current not in (key, key + ["created_at", "id"]):
        raise RuntimeError("Unexpected columns in research_step_reviews")
    op.drop_index("research_step_reviews", table_name="research_runs")
    op.create_index("research_step_reviews", "research_runs", target,
                    sqlite_where=reviews, postgresql_where=reviews)


def downgrade():
    raise NotImplementedError("Restore the pre-upgrade backup before using an older release")
