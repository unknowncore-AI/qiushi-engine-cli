"""Keep Session publication order separate from large message bodies."""
from alembic import op
import sqlalchemy as sa


revision = "research_publications"
down_revision = "research_run_pages"
branch_labels = None
depends_on = None


def upgrade():
    published = sa.text("""kind='decision_request' OR (kind='communication' AND actor IN
        ('SessionSpirit','Agent1','Agent2','Agent3','Agent4'))""")
    op.create_index("research_publication_order", "research_messages", ["session_id", "seq", "id"],
                    sqlite_where=published, postgresql_where=published)


def downgrade():
    op.drop_index("research_publication_order", table_name="research_messages")
