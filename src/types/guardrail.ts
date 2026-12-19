export type GuardrailFinding =
  | "destructiveCommand" | "rootDeletion" | "diskOverwrite" | "systemShutdown"
  | "permissionChange" | "invisibleCharacters" | "controlCharacters"
  | "ansiEscape" | "multilinePaste" | "untrackedInput" | "extensionPolicy";

export interface InputReview {
  id: string;
  host: string;
  originalPreview: string;
  sanitizedPreview: string;
  severity: "warn" | "confirmHost" | "block";
  findings: GuardrailFinding[];
  requiresSanitization: boolean;
  hasSendableInput: boolean;
}

export type InputOutcome = { kind: "sent" } | { kind: "review"; review: InputReview };

export interface InputResolution {
  cancel: boolean;
  confirmedHost: string;
  applySanitization: boolean;
}
