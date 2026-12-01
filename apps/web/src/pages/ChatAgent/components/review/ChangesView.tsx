import React from 'react';
import { ChevronRight, GitPullRequest, RefreshCw } from 'lucide-react';
import { cn } from '@/lib/utils';
import {
  createReview, getWorkspaceGitDiff, getWorkspaceGitStatus, listReviews, listWorkspaceRepos,
  type GitStatus, type ReviewView, type WorkspaceRepo, type WorktreeDiff,
} from '../../utils/api/reviews';
import { PatchLines } from './PatchLines';

interface Props {
  workspaceId: string;
  threadId: string | null;
  onOpenReview: (reviewId: string | null) => void;
}

function errorText(error: unknown, fallback: string): string {
  if (error && typeof error === 'object' && 'response' in error) {
    const data = (error as { response?: { data?: unknown } }).response?.data;
    if (data && typeof data === 'object') {
      if ('message' in data && typeof (data as { message?: unknown }).message === 'string') {
        return (data as { message: string }).message;
      }
      if ('detail' in data) {
        const detail = (data as { detail?: unknown }).detail;
        if (typeof detail === 'string') return detail;
        if (detail && typeof detail === 'object' && 'message' in detail && typeof (detail as { message?: unknown }).message === 'string') {
          return (detail as { message: string }).message;
        }
      }
    }
  }
  return error instanceof Error && error.message ? error.message : fallback;
}

function changeLabel(status: string): string {
  switch (status) {
    case 'added': case 'untracked': return '+';
    case 'deleted': return '−';
    case 'renamed': case 'copied': return '→';
    default: return '~';
  }
}

/** The workspace's uncommitted changes, one repo at a time; Create review is a second step. */
export default function ChangesView({ workspaceId, threadId, onOpenReview }: Props): React.ReactElement {
  const [repos, setRepos] = React.useState<WorkspaceRepo[]>([]);
  const [reposLoading, setReposLoading] = React.useState(true);
  const [reposError, setReposError] = React.useState('');
  const [selectedRepo, setSelectedRepo] = React.useState<string | null>(null);

  const [status, setStatus] = React.useState<GitStatus | null>(null);
  const [statusLoading, setStatusLoading] = React.useState(false);
  const [statusError, setStatusError] = React.useState('');
  const [activeFile, setActiveFile] = React.useState<string | null>(null);

  const [diff, setDiff] = React.useState<WorktreeDiff | null>(null);
  const [diffLoading, setDiffLoading] = React.useState(false);
  const [diffError, setDiffError] = React.useState('');

  const [reloadSeq, setReloadSeq] = React.useState(0);
  const [showCreate, setShowCreate] = React.useState(false);
  const [createRepo, setCreateRepo] = React.useState('');
  const [baseRef, setBaseRef] = React.useState('HEAD~1');
  const [headSha, setHeadSha] = React.useState('');
  const [creating, setCreating] = React.useState(false);
  const [createError, setCreateError] = React.useState('');
  const [reviews, setReviews] = React.useState<ReviewView[]>([]);

  React.useEffect(() => {
    let cancelled = false;
    setReposLoading(true); setReposError('');
    listWorkspaceRepos(workspaceId)
      .then((found) => {
        if (cancelled) return;
        setRepos(found);
        setSelectedRepo((prev) => (prev && found.some((repo) => repo.path === prev) ? prev : found[0]?.path ?? null));
      })
      .catch((error) => {
        if (cancelled) return;
        setRepos([]); setSelectedRepo(null); setReposError(errorText(error, '加载仓库失败'));
      })
      .finally(() => { if (!cancelled) setReposLoading(false); });
    return () => { cancelled = true; };
  }, [workspaceId, reloadSeq]);

  React.useEffect(() => {
    if (!selectedRepo) {
      setStatus(null); setStatusError(''); setActiveFile(null); setStatusLoading(false);
      return;
    }
    let cancelled = false;
    setStatus(null); setStatusError(''); setActiveFile(null);
    setStatusLoading(true);
    getWorkspaceGitStatus(workspaceId, selectedRepo)
      .then((next) => {
        if (cancelled) return;
        setStatus(next);
        setActiveFile(next.files[0]?.path ?? null);
      })
      .catch((error) => { if (!cancelled) setStatusError(errorText(error, '加载 changes 失败')); })
      .finally(() => { if (!cancelled) setStatusLoading(false); });
    return () => { cancelled = true; };
  }, [workspaceId, selectedRepo, reloadSeq]);

  React.useEffect(() => {
    if (!selectedRepo || !activeFile) {
      setDiff(null); setDiffError(''); setDiffLoading(false);
      return;
    }
    let cancelled = false;
    setDiff(null); setDiffError(''); setDiffLoading(true);
    getWorkspaceGitDiff(workspaceId, selectedRepo, activeFile)
      .then((next) => { if (!cancelled) setDiff(next); })
      .catch((error) => { if (!cancelled) setDiffError(errorText(error, '加载 diff 失败')); })
      .finally(() => { if (!cancelled) setDiffLoading(false); });
    return () => { cancelled = true; };
  }, [workspaceId, selectedRepo, activeFile, reloadSeq]);

  React.useEffect(() => {
    if (!threadId) { setReviews([]); return; }
    let cancelled = false;
    listReviews(workspaceId, threadId)
      .then((next) => { if (!cancelled) setReviews(next); })
      .catch(() => { /* the recent list is an aside; changes still work without it */ });
    return () => { cancelled = true; };
  }, [workspaceId, threadId, reloadSeq]);

  const selected = repos.find((repo) => repo.path === selectedRepo) ?? null;

  function openCreate(): void {
    setCreateRepo(selectedRepo ?? repos[0]?.path ?? '');
    setCreateError('');
    setShowCreate(true);
  }

  async function create(): Promise<void> {
    if (!threadId || !createRepo || !baseRef.trim()) return;
    setCreating(true); setCreateError('');
    try {
      const created = await createReview(workspaceId, {
        thread_id: threadId,
        repo_path: createRepo,
        base_ref: baseRef.trim(),
        head_sha: headSha.trim() || undefined,
      });
      setShowCreate(false);
      onOpenReview(created.id);
    } catch (error) {
      setCreateError(errorText(error, '创建 review 失败'));
    } finally {
      setCreating(false);
    }
  }

  return (
    <div className="flex h-full flex-col overflow-hidden text-sm">
      <div className="flex shrink-0 items-center gap-2 border-b px-3 py-2" style={{ borderColor: 'var(--color-border-subtle)' }}>
        <GitPullRequest className="h-4 w-4" />
        <span className="font-semibold">Changes</span>
        {selected && <span className="font-mono text-xs" style={{ color: 'var(--color-text-tertiary)' }}>{selected.path}</span>}
        <button className="ml-auto inline-flex items-center gap-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }} onClick={() => setReloadSeq((n) => n + 1)}>
          <RefreshCw className="h-3 w-3" />刷新
        </button>
        <button
          className="inline-flex items-center gap-1 rounded bg-blue-600 px-2 py-1 text-xs font-medium text-white disabled:opacity-50"
          disabled={repos.length === 0}
          onClick={openCreate}
        >
          Create review
        </button>
      </div>

      <div className="flex min-h-0 flex-1">
        <aside className="w-56 shrink-0 overflow-y-auto border-r p-2" style={{ borderColor: 'var(--color-border-subtle)' }}>
          <div className="mb-2 px-1 text-xs font-medium" style={{ color: 'var(--color-text-tertiary)' }}>Repositories</div>
          {reposLoading && <p className="px-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>加载中…</p>}
          {!reposLoading && reposError && <p className="px-1 text-xs" style={{ color: 'var(--color-loss)' }}>{reposError}</p>}
          {repos.map((repo) => {
            const active = repo.path === selectedRepo;
            return (
              <button
                key={repo.path}
                className={cn('mb-1 flex w-full flex-col rounded px-2 py-1.5 text-left text-xs', active && 'bg-white/10')}
                onClick={() => setSelectedRepo(repo.path)}
              >
                <span className="flex w-full items-center gap-1">
                  <span className="truncate font-mono">{repo.name || repo.path}</span>
                  {repo.dirty && <span className="rounded-full bg-amber-500/15 px-1.5 text-[10px] text-amber-500">dirty</span>}
                </span>
                <span className="flex w-full items-center gap-2" style={{ color: 'var(--color-text-tertiary)' }}>
                  <span className="truncate">{repo.branch || 'detached'}</span>
                  <span className="ml-auto whitespace-nowrap">{repo.changed_files} changed</span>
                  <ChevronRight className="h-3 w-3" />
                </span>
              </button>
            );
          })}
          {!reposLoading && !reposError && repos.length === 0 && (
            <p className="px-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>没有 git 仓库。</p>
          )}
        </aside>

        <section className="flex min-w-0 flex-1 flex-col">
          {showCreate ? (
            <CreateReviewForm
              repos={repos}
              threadId={threadId}
              createRepo={createRepo}
              baseRef={baseRef}
              headSha={headSha}
              creating={creating}
              error={createError}
              dirty={selected?.dirty ?? false}
              reviews={reviews}
              onRepo={setCreateRepo}
              onBaseRef={setBaseRef}
              onHeadSha={setHeadSha}
              onCancel={() => setShowCreate(false)}
              onCreate={() => void create()}
              onOpenReview={onOpenReview}
            />
          ) : (
            <ChangesBody
              repos={repos}
              reposLoading={reposLoading}
              reposError={reposError}
              selected={selected}
              status={status}
              statusLoading={statusLoading}
              statusError={statusError}
              activeFile={activeFile}
              diff={diff}
              diffLoading={diffLoading}
              diffError={diffError}
              onFile={setActiveFile}
            />
          )}
        </section>
      </div>
    </div>
  );
}

function ChangesBody({ repos, reposLoading, reposError, selected, status, statusLoading, statusError, activeFile, diff, diffLoading, diffError, onFile }: {
  repos: WorkspaceRepo[];
  reposLoading: boolean;
  reposError: string;
  selected: WorkspaceRepo | null;
  status: GitStatus | null;
  statusLoading: boolean;
  statusError: string;
  activeFile: string | null;
  diff: WorktreeDiff | null;
  diffLoading: boolean;
  diffError: string;
  onFile: (path: string) => void;
}): React.ReactElement {
  if (!reposLoading && !reposError && repos.length === 0) {
    return (
      <div className="flex h-full items-center justify-center p-6 text-center">
        <div>
          <p className="text-sm">工作区里没有 git 仓库。</p>
          <p className="mt-1 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>只有包含 .git 的目录会出现在这里；非 git 目录不会报错。</p>
        </div>
      </div>
    );
  }
  if (!selected) {
    return <p className="p-6 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>{reposLoading ? '加载中…' : '选择一个仓库查看 changes。'}</p>;
  }
  const files = status?.files ?? [];
  return (
    <>
      <div className="flex shrink-0 items-center gap-2 border-b px-3 py-1.5 text-xs" style={{ borderColor: 'var(--color-border-subtle)', color: 'var(--color-text-secondary)' }}>
        <span className="font-mono">{selected.path}</span>
        <span>{status?.branch || selected.branch || 'detached'}</span>
        {status?.dirty ? <span className="rounded-full bg-amber-500/15 px-1.5 text-[10px] text-amber-500">dirty</span> : <span style={{ color: 'var(--color-text-tertiary)' }}>clean</span>}
        <span className="ml-auto" style={{ color: 'var(--color-text-tertiary)' }}>{files.length} changed</span>
      </div>
      {statusError && <p className="px-3 py-2 text-xs" style={{ color: 'var(--color-loss)' }}>{statusError}</p>}
      {statusLoading && !status && <p className="p-4 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>加载中…</p>}
      {!statusLoading && !statusError && status && files.length === 0 && (
        <p className="p-4 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>没有未提交的改动。</p>
      )}
      {files.length > 0 && (
        <div className="flex min-h-0 flex-1">
          <div className="w-56 shrink-0 overflow-y-auto border-r p-2" style={{ borderColor: 'var(--color-border-subtle)' }}>
            {files.map((change) => (
              <button
                key={change.path}
                className={cn('mb-1 flex w-full items-center gap-1 rounded px-2 py-1.5 text-left text-xs', activeFile === change.path && 'bg-white/10')}
                onClick={() => onFile(change.path)}
              >
                <span className="w-3 shrink-0 text-center font-mono" style={{ color: 'var(--color-text-tertiary)' }}>{changeLabel(change.status)}</span>
                <span className="truncate font-mono">{change.path}</span>
                <span className="ml-auto whitespace-nowrap" style={{ color: 'var(--color-text-tertiary)' }}>{change.additions ?? 0}+ {change.deletions ?? 0}-</span>
              </button>
            ))}
          </div>
          <div className="min-w-0 flex-1 overflow-auto">
            {!activeFile ? <p className="p-4 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>选择一个文件查看 diff。</p> : (
              <div>
                <div className="sticky top-0 z-10 border-b px-3 py-2 text-xs font-mono" style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-elevated)' }}>{activeFile}</div>
                {diffLoading && <p className="p-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>加载中…</p>}
                {diffError && <p className="p-3 text-xs" style={{ color: 'var(--color-loss)' }}>{diffError}</p>}
                {!diffLoading && !diffError && diff?.binary && <p className="p-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>Binary file，不展示内容。</p>}
                {!diffLoading && !diffError && diff && !diff.binary && (
                  diff.patch.trim()
                    ? <PatchLines patch={diff.patch} />
                    : <p className="p-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>没有 diff。</p>
                )}
              </div>
            )}
          </div>
        </div>
      )}
    </>
  );
}

function CreateReviewForm({ repos, threadId, createRepo, baseRef, headSha, creating, error, dirty, reviews, onRepo, onBaseRef, onHeadSha, onCancel, onCreate, onOpenReview }: {
  repos: WorkspaceRepo[];
  threadId: string | null;
  createRepo: string;
  baseRef: string;
  headSha: string;
  creating: boolean;
  error: string;
  dirty: boolean;
  reviews: ReviewView[];
  onRepo: (path: string) => void;
  onBaseRef: (value: string) => void;
  onHeadSha: (value: string) => void;
  onCancel: () => void;
  onCreate: () => void;
  onOpenReview: (reviewId: string | null) => void;
}): React.ReactElement {
  return (
    <div className="flex h-full flex-col overflow-y-auto p-4 text-sm">
      <div className="mb-1 flex items-center gap-2">
        <GitPullRequest className="h-4 w-4" />
        <span className="font-semibold">Create review</span>
      </div>
      <p className="mb-4 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>选择一个仓库和已提交的 base/head。Changes 里的未提交改动不用先填这些。</p>
      <div className="grid max-w-md gap-2">
        <label className="grid gap-1 text-xs">
          <span style={{ color: 'var(--color-text-tertiary)' }}>Repository</span>
          <select
            className="rounded border px-2 py-1.5 text-sm"
            style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }}
            value={createRepo}
            onChange={(event) => onRepo(event.target.value)}
          >
            {repos.map((repo) => <option key={repo.path} value={repo.path}>{repo.path}</option>)}
          </select>
        </label>
        <label className="grid gap-1 text-xs">
          <span style={{ color: 'var(--color-text-tertiary)' }}>Base ref</span>
          <input
            className="rounded border px-2 py-1.5 text-sm"
            style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }}
            value={baseRef}
            onChange={(event) => onBaseRef(event.target.value)}
          />
        </label>
        <label className="grid gap-1 text-xs">
          <span style={{ color: 'var(--color-text-tertiary)' }}>Head（留空 = HEAD）</span>
          <input
            className="rounded border px-2 py-1.5 text-sm"
            style={{ borderColor: 'var(--color-border-subtle)', background: 'var(--color-bg-input)' }}
            value={headSha}
            onChange={(event) => onHeadSha(event.target.value)}
          />
        </label>
        {dirty && <p className="text-xs text-amber-500">这个仓库有未提交改动。Changes 仍可查看；创建 review 需要已提交的 range。</p>}
        {!threadId && <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>打开一个线程后才能创建 review。</p>}
        {error && <p className="text-xs" style={{ color: 'var(--color-loss)' }}>{error}</p>}
        <div className="mt-1 flex items-center gap-2">
          <button className="rounded bg-blue-600 px-2 py-1.5 text-xs font-medium text-white disabled:opacity-50" disabled={!threadId || !createRepo || !baseRef.trim() || creating} onClick={onCreate}>
            {creating ? '创建中…' : 'Create'}
          </button>
          <button className="text-xs" style={{ color: 'var(--color-text-tertiary)' }} onClick={onCancel}>Cancel</button>
        </div>
      </div>

      <div className="mt-6">
        <div className="mb-2 text-xs font-medium" style={{ color: 'var(--color-text-tertiary)' }}>最近的 review</div>
        {reviews.length === 0 && <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>还没有 review。</p>}
        {reviews.map((review) => (
          <button key={review.id} className="mb-1 flex w-full items-center gap-2 rounded border px-3 py-2 text-left text-xs hover:bg-white/5" style={{ borderColor: 'var(--color-border-subtle)' }} onClick={() => onOpenReview(review.id)}>
            <GitPullRequest className="h-3.5 w-3.5" />
            <span className="font-mono">{review.repo_path}</span>
            <span className="font-mono">{review.base_sha.slice(0, 7)} → {review.head_sha.slice(0, 7)}</span>
            <span className="ml-auto" style={{ color: 'var(--color-text-tertiary)' }}>{review.comment_count} 评论 · {review.status}</span>
            <ChevronRight className="h-3 w-3" />
          </button>
        ))}
      </div>
    </div>
  );
}
