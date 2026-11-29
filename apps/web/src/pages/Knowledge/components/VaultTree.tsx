/**
 * The vault's folder tree, as a column of rows.
 *
 * A row is a button, not a link: opening a note changes the page's `?note=`
 * (so it is linkable and Back works) but the tree keeps its own scroll and
 * expansion, which a route change would throw away.
 *
 * The markup is nested lists and disclosure buttons, not an ARIA `tree`: a
 * tree role promises arrow-key navigation and roving focus, which this P0
 * column does not implement. Tab + Enter on the buttons is the whole keyboard
 * contract, and `aria-expanded` on the folder button is what the browser
 * reports for it.
 */
import { useTranslation } from 'react-i18next';
import {
  BookMarked,
  Building2,
  ChevronRight,
  FileText,
  Folder,
  FolderOpen,
  LineChart,
  type LucideIcon,
} from 'lucide-react';

import { vaultGlyph, type VaultGlyph, type VaultNode } from '../utils/vaultTree';

const GLYPHS: Record<VaultGlyph, LucideIcon> = {
  folder: Folder,
  entity: Building2,
  stock: LineChart,
  index: BookMarked,
  note: FileText,
};

interface VaultTreeProps {
  nodes: readonly VaultNode[];
  /** The note in the reading pane; its row is drawn selected. */
  selectedPath: string | null;
  /** Folders the reader has closed. Open by default: a vault is small, and a
   *  tree that starts collapsed hides the one thing this page exists to show. */
  collapsed: ReadonlySet<string>;
  onToggleFolder: (path: string) => void;
  onOpenNote: (path: string) => void;
}

export default function VaultTree({
  nodes,
  selectedPath,
  collapsed,
  onToggleFolder,
  onOpenNote,
}: VaultTreeProps) {
  const { t } = useTranslation();

  const draw = (list: readonly VaultNode[], depth: number) =>
    list.map((node) => {
      const Glyph = GLYPHS[vaultGlyph(node.kind, node.frontmatter, node.path)];
      const isFolder = node.kind === 'dir';
      const open = isFolder && !collapsed.has(node.path);
      const Icon = isFolder && open ? FolderOpen : Glyph;
      const selected = !isFolder && node.path === selectedPath;
      return (
        <li key={node.path}>
          <button
            type="button"
            className={`knowledge-tree-row${selected ? ' is-selected' : ''}`}
            style={{ paddingLeft: 10 + depth * 14 }}
            title={node.path}
            aria-expanded={isFolder ? open : undefined}
            aria-current={selected ? 'true' : undefined}
            onClick={() => (isFolder ? onToggleFolder(node.path) : onOpenNote(node.path))}
          >
            <span className={`knowledge-tree-twisty${open ? ' is-open' : ''}`} aria-hidden="true">
              {isFolder ? <ChevronRight size={12} /> : null}
            </span>
            <Icon size={13} className="knowledge-tree-icon" aria-hidden="true" />
            <span className="knowledge-tree-label">{node.name}</span>
          </button>
          {isFolder && open && node.children.length > 0 ? (
            <ul>{draw(node.children, depth + 1)}</ul>
          ) : null}
        </li>
      );
    });

  return (
    <ul className="knowledge-tree-list" aria-label={t('knowledge.tree.label')}>
      {draw(nodes, 0)}
    </ul>
  );
}
