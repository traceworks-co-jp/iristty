export type SftpEntryKind = "file" | "directory" | "symlink" | "other";

export interface SftpEntry {
  name: string;
  kind: SftpEntryKind;
  size: number | null;
  permissions: number | null;
  modifiedAtSec: number | null;
}

export interface SftpDirectory {
  canonicalPath: string;
  entries: SftpEntry[];
}

export interface SftpSaveReview {
  id: string;
  destination: string;
  requireHost: boolean;
}

export type SftpMutation =
  | { kind: "mkdir"; path: string }
  | { kind: "rename"; from: string; to: string }
  | { kind: "remove"; path: string }
  | { kind: "chmod"; path: string; mode: number };
