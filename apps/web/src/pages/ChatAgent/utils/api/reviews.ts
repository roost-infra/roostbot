/** Git review API：路径只从 lib/roostbot/endpoints 取。 */
import { api } from '@/api/client';
import { paths } from '@/lib/roostbot/endpoints';

export interface ReviewView {
  id: string;
  workspace_id: string;
  thread_id: string;
  bot_id: string | null;
  repo_path: string;
  base_ref: string;
  base_sha: string;
  head_sha: string;
  status: 'open' | 'sent' | 'closed';
  created_by: string;
  created_at: string;
  sent_at: string | null;
  closed_at: string | null;
  comment_count: number;
  unread: number;
}

export interface DiffFile {
  path: string;
  old_path: string | null;
  status: 'added' | 'deleted' | 'renamed' | 'copied' | 'modified';
  old_blob_sha: string | null;
  new_blob_sha: string | null;
  additions: number;
  deletions: number;
  binary: boolean;
  patch: string;
  truncated: boolean;
}

export interface ReviewDiff {
  review_id: string;
  base_sha: string;
  head_sha: string;
  files: DiffFile[];
  truncated: boolean;
}

/** A git repository discovered under the workspace root. Paths are relative to that root. */
export interface WorkspaceRepo {
  path: string;
  name: string;
  branch: string | null;
  head_sha: string | null;
  dirty: boolean;
  changed_files: number;
  /** True when this repo sits inside another repo rather than directly under the root. */
  nested?: boolean;
}

/** One worktree change, as `git status` reports it. */
export interface GitChange {
  path: string;
  old_path?: string | null;
  status: string;
  additions: number;
  deletions: number;
  binary: boolean;
}

export interface GitStatus {
  repo_path: string;
  branch: string | null;
  head_sha: string | null;
  dirty: boolean;
  files: GitChange[];
  truncated?: boolean;
}

/** The uncommitted diff of one file in one repo. */
export interface WorktreeDiff {
  repo_path: string;
  path: string;
  old_path?: string | null;
  status?: string;
  patch: string;
  binary: boolean;
  truncated?: boolean;
  additions?: number;
  deletions?: number;
  old_blob_sha?: string | null;
  new_blob_sha?: string | null;
}

export interface ReviewMessage {
  id: string;
  seq: number;
  author: string;
  body: string;
  created_at: string;
}

export interface ReviewComment {
  id: string;
  review_id: string;
  path: string;
  side: 'old' | 'new' | null;
  line: number | null;
  blob_sha: string | null;
  body: string;
  author: string;
  resolved_at: string | null;
  created_at: string;
  updated_at: string;
  unread: boolean;
  messages: ReviewMessage[];
}

/**
 * The repo list is a bare array, but older server builds wrapped it; accept
 * both so a mixed deploy does not blank the Changes view.
 */
export async function listWorkspaceRepos(workspaceId: string): Promise<WorkspaceRepo[]> {
  const { data } = await api.get<WorkspaceRepo[] | { repos: WorkspaceRepo[] }>(paths.workspaceRepos(workspaceId));
  return Array.isArray(data) ? data : data.repos ?? [];
}

export async function getWorkspaceGitStatus(workspaceId: string, repoPath: string): Promise<GitStatus> {
  const { data } = await api.get<GitStatus>(paths.workspaceGitStatus(workspaceId), { params: { repo: repoPath } });
  return data;
}

export async function getWorkspaceGitDiff(
  workspaceId: string,
  repoPath: string,
  path: string,
): Promise<WorktreeDiff> {
  const { data } = await api.get<WorktreeDiff>(paths.workspaceGitDiff(workspaceId), { params: { repo: repoPath, path } });
  return data;
}

export async function listReviews(workspaceId: string, threadId: string): Promise<ReviewView[]> {
  const { data } = await api.get<ReviewView[]>(paths.codeReviews(workspaceId), { params: { thread_id: threadId } });
  return data;
}

export async function createReview(
  workspaceId: string,
  body: { thread_id: string; base_ref: string; head_sha?: string; repo_path: string },
): Promise<ReviewView> {
  const { data } = await api.post<ReviewView>(paths.codeReviews(workspaceId), body);
  return data;
}

export async function getReview(workspaceId: string, reviewId: string): Promise<ReviewView> {
  const { data } = await api.get<ReviewView>(paths.codeReview(workspaceId, reviewId));
  return data;
}

export async function getReviewDiff(workspaceId: string, reviewId: string): Promise<ReviewDiff> {
  const { data } = await api.get<ReviewDiff>(paths.codeReviewDiff(workspaceId, reviewId));
  return data;
}

export async function listReviewComments(workspaceId: string, reviewId: string): Promise<ReviewComment[]> {
  const { data } = await api.get<ReviewComment[]>(paths.codeReviewComments(workspaceId, reviewId));
  return data;
}

export async function createReviewComment(
  workspaceId: string,
  reviewId: string,
  body: { path: string; side?: 'old' | 'new'; line?: number; blob_sha?: string | null; body: string },
): Promise<ReviewComment> {
  const { data } = await api.post<ReviewComment>(paths.codeReviewComments(workspaceId, reviewId), body);
  return data;
}

export async function updateReviewComment(
  workspaceId: string,
  reviewId: string,
  commentId: string,
  body: { body?: string; resolved?: boolean },
): Promise<ReviewComment> {
  const { data } = await api.patch<ReviewComment>(paths.codeReviewComment(workspaceId, reviewId, commentId), body);
  return data;
}

export async function replyReviewComment(
  workspaceId: string,
  reviewId: string,
  commentId: string,
  body: string,
): Promise<ReviewComment> {
  const { data } = await api.post<ReviewComment>(paths.codeReviewCommentMessages(workspaceId, reviewId, commentId), { body });
  return data;
}

export async function markReviewCommentRead(workspaceId: string, reviewId: string, commentId: string): Promise<void> {
  await api.post(paths.codeReviewCommentRead(workspaceId, reviewId, commentId));
}

export async function sendReview(workspaceId: string, reviewId: string): Promise<{ review_id: string; status: string; run_id?: string }> {
  const { data } = await api.post(paths.codeReviewSend(workspaceId, reviewId));
  return data;
}
