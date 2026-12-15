/**
 * Returns the message of a thrown value without ever throwing in turn.
 */
export function describeFailure(thrown: unknown): string {
  try {
    if (
      ((typeof thrown === "object" && thrown !== null) ||
        typeof thrown === "function") &&
      "message" in thrown &&
      typeof thrown.message === "string"
    ) {
      return thrown.message;
    }
    return String(thrown);
  } catch {
    // Reading or converting the value threw.
  }
  return "error could not be converted to text";
}
