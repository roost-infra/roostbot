import React from 'react';
import { GitPullRequest, Send, MessageSquare, Check, ChevronRight, RefreshCw } from 'lucide-react';
import { cn } from '@/lib/utils';
import {
  createReview, createReviewComment, getReview, getReviewDiff, listReviewComments, listReviews,
  sendReview, updateReviewComment, type ReviewComment, type ReviewDiff, type ReviewView,
} from '../../utils/api/reviews';

interface Props {
  workspaceId: string;
  threadId: string | null;
  reviewId: string | null;
  onOpenReview: (reviewId: string | null) => void;
}

type DiffLine = { kind: 'ctx' | 'add' | 'del' | 'hunk'; oldNo?: number; newNo?: number; text: string };

function parsePatch(patch: string): DiffLine[] {
  const out: DiffLine[] = [];
  let oldNo = 0; let newNo = 0;
  for (const raw of patch.split('\n')) {
    if (raw.startsWith('@@')) {
      const match = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(raw);
      if (match) { oldNo = Number(match[1]); newNo = Number(match[2]); }
      out.push({ kind: 'hunk', text: raw });
    } else if (raw.startsWith('+') && !raw.startsWith('+++')) {
      out.push({ kind: 'add', newNo, text: raw.slice(1) }); newNo += 1;
    } else if (raw.startsWith('-') && !raw.startsWith('---')) {
      out.push({ kind: 'del', oldNo, text: raw.slice(1) }); oldNo += 1;
    } else if (raw.startsWith(' ')) {
      out.push({ kind: 'ctx', oldNo, newNo, text: raw.slice(1) }); oldNo += 1; newNo += 1;
    } else if (raw && !raw.startsWith('\\')) {
      out.push({ kind: 'ctx', text: raw });
    }
  }
  return out;
}


function CommentThread({ workspaceId, reviewId, comment, onChanged }: {
  workspaceId: string; reviewId: string; comment: ReviewComment; onChanged: () => void;
}) {
  const [resolved, setResolved] = React.useState(Boolean(comment.resolved_at));
  return (
    <div className="my-2 rounded-md border px-3 py-2 text-xs" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-elevated)' }}>
      <div className="mb-1 flex items-center gap-2" style={{ color: 'var(--color-text-secondary)' }}>
        <MessageSquare className="h-3 w-3" />
        <span className="font-medium">{comment.author}</span>
        <span>{new Date(comment.created_at).toLocaleString()}</span>
        {comment.unread && <span className="rounded-full bg-blue-500/15 px-1.5 text-[10px] text-blue-500">new</span>}
        <button
          className="ml-auto inline-flex items-center gap-1"
          style={{ color: resolved ? 'var(--color-profit)' : 'var(--color-text-tertiary)' }}
          onClick={async () => {
            const next = !resolved;
            await updateReviewComment(workspaceId, reviewId, comment.id, { resolved: next });
            setResolved(next); onChanged();
          }}
        >
          <Check className="h-3 w-3" />{resolved ? '已解决' : '解决'}
        </button>
      </div>
      <p className="whitespace-pre-wrap" style={{ color: 'var(--color-text-primary)' }}>{comment.body}</p>
      {comment.messages.map((message) => (
        <p key={message.id} className="mt-1 border-l-2 pl-2 whitespace-pre-wrap" style={{ borderColor: 'var(--color-border-subtle)', color: 'var(--color-text-secondary)' }}>
          {message.body}
        </p>
      ))}
    </div>
  );
}

export default function ReviewPanel({ workspaceId, threadId, reviewId, onOpenReview }: Props): React.ReactElement {
  const [reviews, setReviews] = React.useState<ReviewView[]>([]);
  const [review, setReview] = React.useState<ReviewView | null>(null);
  const [diff, setDiff] = React.useState<ReviewDiff | null>(null);
  const [comments, setComments] = React.useState<ReviewComment[]>([]);
  const [loading, setLoading] = React.useState(false);
  const [error, setError] = React.useState('');
  const [baseRef, setBaseRef] = React.useState('HEAD~1');
  const [headSha, setHeadSha] = React.useState('');
  const [creating, setCreating] = React.useState(false);
  const [sending, setSending] = React.useState(false);
  const [activeFile, setActiveFile] = React.useState<string | null>(null);
  const [composer, setComposer] = React.useState<{ path: string; side: 'old' | 'new'; line: number; blob?: string | null } | null>(null);
  const [draft, setDraft] = React.useState('');

  const loadList = React.useCallback(async () => {
    if (!threadId) return;
    setLoading(true); setError('');
    try { setReviews(await listReviews(workspaceId, threadId)); }
    catch (e) { setError(e instanceof Error ? e.message : '加载 review 失败'); }
    finally { setLoading(false); }
  }, [workspaceId, threadId]);

  const loadDetail = React.useCallback(async (id: string) => {
    setLoading(true); setError('');
    try {
      const [r, d, c] = await Promise.all([getReview(workspaceId, id), getReviewDiff(workspaceId, id), listReviewComments(workspaceId, id)]);
      setReview(r); setDiff(d); setComments(c); setActiveFile((prev) => prev && d.files.some((f) => f.path === prev) ? prev : d.files[0]?.path ?? null);
    } catch (e) { setError(e instanceof Error ? e.message : '加载 review 失败'); }
    finally { setLoading(false); }
  }, [workspaceId]);

  React.useEffect(() => { if (reviewId) void loadDetail(reviewId); else { setReview(null); setDiff(null); setComments([]); void loadList(); } }, [reviewId, loadDetail, loadList]);

  async function create() {
    if (!threadId || !baseRef.trim()) return;
    setCreating(true); setError('');
    try {
      const created = await createReview(workspaceId, { thread_id: threadId, base_ref: baseRef.trim(), head_sha: headSha.trim() || undefined, repo_path: '.' });
      onOpenReview(created.id);
    } catch (e) { setError(e instanceof Error ? e.message : '创建 review 失败'); }
    finally { setCreating(false); }
  }

  async function submitComment() {
    if (!review || !composer || !draft.trim()) return;
    const text = draft.trim(); setDraft('');
    try {
      const comment = await createReviewComment(workspaceId, review.id, { path: composer.path, side: composer.side, line: composer.line, blob_sha: composer.blob ?? undefined, body: text });
      setComments((prev) => [...prev, comment]); setComposer(null);
    } catch (e) { setError(e instanceof Error ? e.message : '评论失败'); }
  }

  async function send() {
    if (!review) return;
    setSending(true); setError('');
    try { await sendReview(workspaceId, review.id); await loadDetail(review.id); }
    catch (e) { setError(e instanceof Error ? e.message : '发送失败'); }
    finally { setSending(false); }
  }

  if (!threadId) return <div className="p-6 text-sm" style={{ color: 'var(--color-text-tertiary)' }}>打开一个线程后才能创建 review。</div>;

  if (!review) {
    return (
      <div className="flex h-full flex-col overflow-y-auto p-4 text-sm">
        <div className="mb-4 flex items-center gap-2">
          <GitPullRequest className="h-4 w-4" />
          <span className="font-semibold">Code review</span>
          <button className="ml-auto inline-flex items-center gap-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }} onClick={() => void loadList()}><RefreshCw className="h-3 w-3" />刷新</button>
        </div>
        <div className="mb-5 rounded-lg border p-3" style={{ borderColor: 'var(--color-border-subtle)' }}>
          <div className="mb-2 text-xs font-medium">新建 review</div>
          <div className="grid gap-2">
            <label className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>Base ref</label>
            <input className="rounded border px-2 py-1.5 text-sm" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }} value={baseRef} onChange={(e) => setBaseRef(e.target.value)} />
            <label className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>Head（留空 = HEAD）</label>
            <input className="rounded border px-2 py-1.5 text-sm" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }} value={headSha} onChange={(e) => setHeadSha(e.target.value)} />
            <button className="mt-1 rounded bg-blue-600 px-2 py-1.5 text-xs font-medium text-white disabled:opacity-50" disabled={creating || !baseRef.trim()} onClick={() => void create()}>{creating ? '创建中…' : '创建 review'}</button>
          </div>
          {error && <p className="mt-2 text-xs" style={{ color: 'var(--color-loss)' }}>{error}</p>}
        </div>
        <div className="space-y-2">
          <div className="text-xs font-medium" style={{ color: 'var(--color-text-tertiary)' }}>最近的 review</div>
          {loading && <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>加载中…</p>}
          {reviews.map((r) => (
            <button key={r.id} className="flex w-full items-center gap-2 rounded border px-3 py-2 text-left text-xs hover:bg-white/5" style={{ borderColor: 'var(--color-border-subtle)' }} onClick={() => onOpenReview(r.id)}>
              <GitPullRequest className="h-3.5 w-3.5" />
              <span className="font-mono">{r.base_sha.slice(0, 7)} → {r.head_sha.slice(0, 7)}</span>
              <span className="ml-auto" style={{ color: 'var(--color-text-tertiary)' }}>{r.comment_count} 评论 · {r.status}</span>
              <ChevronRight className="h-3 w-3" />
            </button>
          ))}
          {!loading && reviews.length === 0 && <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>还没有 review。</p>}
        </div>
      </div>
    );
  }

  const files = diff?.files ?? [];
  const file = files.find((f) => f.path === activeFile) ?? files[0];
  const sent = review.status === 'sent';
  return (
    <div className="flex h-full flex-col overflow-hidden text-sm">
      <div className="flex shrink-0 items-center gap-2 border-b px-3 py-2" style={{ borderColor: 'var(--color-border-subtle)' }}>
        <button className="text-xs" style={{ color: 'var(--color-text-tertiary)' }} onClick={() => onOpenReview(null)}>← 列表</button>
        <span className="font-mono text-xs">{review.base_sha.slice(0, 7)} → {review.head_sha.slice(0, 7)}</span>
        <span className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>{file?.additions ?? 0}+ / {file?.deletions ?? 0}-</span>
        <button className="ml-auto inline-flex items-center gap-1 rounded bg-blue-600 px-2 py-1 text-xs font-medium text-white disabled:opacity-50" disabled={sent || sending || comments.filter((c) => !c.resolved_at).length === 0} onClick={() => void send()}>
          <Send className="h-3 w-3" />{sent ? '已发送' : sending ? '发送中…' : '发送 review'}
        </button>
      </div>
      {error && <p className="px-3 py-1 text-xs" style={{ color: 'var(--color-loss)' }}>{error}</p>}
      <div className="flex min-h-0 flex-1">
        <div className="w-48 shrink-0 overflow-y-auto border-r p-2" style={{ borderColor: 'var(--color-border-subtle)' }}>
          {files.map((f) => (
            <button key={f.path} className={cn('mb-1 flex w-full items-center gap-1 rounded px-2 py-1.5 text-left text-xs', activeFile === f.path && 'bg-white/10')} onClick={() => setActiveFile(f.path)}>
              <span className="truncate font-mono">{f.path}</span>
              <span className="ml-auto whitespace-nowrap" style={{ color: 'var(--color-text-tertiary)' }}>{f.additions}+ {f.deletions}-</span>
            </button>
          ))}
          {loading && <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>加载中…</p>}
        </div>
        <div className="min-w-0 flex-1 overflow-auto">
          {!file ? <p className="p-4 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>没有 diff。</p> : (
            <div>
              <div className="sticky top-0 z-10 border-b px-3 py-2 text-xs font-mono" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-elevated)' }}>{file.path}</div>
              {file.binary ? <p className="p-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>Binary file，不展示内容。</p> : (
                <div className="font-mono text-xs leading-5">
                  {parsePatch(file.patch).map((line, index) => {
                    if (line.kind === 'hunk') return <div key={index} className="bg-blue-500/10 px-3 py-1 text-blue-400">{line.text}</div>;
                    const side = line.kind === 'del' ? 'old' : 'new';
                    const no = side === 'old' ? line.oldNo : line.newNo;
                    const anchor = comments.filter((c) => c.path === file.path && c.side === side && c.line === no);
                    return (
                      <div key={index} className={cn('group flex min-w-max items-start gap-2 px-2', line.kind === 'add' && 'bg-green-500/10', line.kind === 'del' && 'bg-red-500/10')}>
                        <span className="w-10 shrink-0 text-right text-[10px]" style={{ color: 'var(--color-text-tertiary)' }}>{line.oldNo ?? ''}</span>
                        <span className="w-10 shrink-0 text-right text-[10px]" style={{ color: 'var(--color-text-tertiary)' }}>{line.newNo ?? ''}</span>
                        <span className="w-4 shrink-0 text-center">{line.kind === 'add' ? '+' : line.kind === 'del' ? '-' : ' '}</span>
                        <span className="whitespace-pre">{line.text}</span>
                        {no && !sent && <button className="sticky right-2 ml-auto hidden shrink-0 rounded border px-1 text-[10px] group-hover:block" style={{ borderColor: 'var(--color-border-subtle)' }} onClick={() => { setComposer({ path: file.path, side, line: no, blob: side === 'new' ? file.new_blob_sha : file.old_blob_sha }); setDraft(''); }}>评论</button>}
                        {anchor.map((comment) => <div key={comment.id} className="w-80"><CommentThread workspaceId={workspaceId} reviewId={review.id} comment={comment} onChanged={() => void loadDetail(review.id)} /></div>)}
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          )}
        </div>
      </div>
      {composer && !sent && (
        <div className="shrink-0 border-t p-3" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-elevated)' }}>
          <div className="mb-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>{composer.path}:{composer.line} · {composer.side}</div>
          <textarea autoFocus className="min-h-16 w-full rounded border p-2 text-xs" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }} placeholder="写一条行级评论… (Cmd/Ctrl+Enter 提交)" value={draft} onChange={(e) => setDraft(e.target.value)} onKeyDown={(e) => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) void submitComment(); }} />
          <div className="mt-1 flex justify-end gap-2">
            <button className="text-xs" style={{ color: 'var(--color-text-tertiary)' }} onClick={() => setComposer(null)}>取消</button>
            <button className="rounded bg-blue-600 px-2 py-1 text-xs text-white disabled:opacity-50" disabled={!draft.trim()} onClick={() => void submitComment()}>提交评论</button>
          </div>
        </div>
      )}
      {!sent && <div className="shrink-0 border-t px-3 py-1.5 text-xs" style={{ borderColor: 'var(--color-border-subtle)', color: 'var(--color-text-tertiary)' }}>{comments.filter((c) => !c.resolved_at).length} 条未解决评论 · 发送后在当前 thread 开一轮</div>}
    </div>
  );
}
