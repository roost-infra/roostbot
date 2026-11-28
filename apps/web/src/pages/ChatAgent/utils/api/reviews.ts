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

export async function listReviews(workspaceId: string, threadId: string): Promise<ReviewView[]> {
  const { data } = await api.get<ReviewView[]>(paths.codeReviews(workspaceId), { params: { thread_id: threadId } });
  return data;
}

export async function createReview(
  workspaceId: string,
  body: { thread_id: string; base_ref: string; head_sha?: string; repo_path?: string },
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
