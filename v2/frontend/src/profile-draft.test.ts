import { describe, expect, it } from "vitest";
import { emptyProfileForm, modelLookup, profileSchema, toProfileDraft } from "./profile-draft";

describe("profile draft", () => {
  it("looks up models with just the URL and key but still requires a name and model to save", () => {
    const form = { ...emptyProfileForm, baseUrl: " https://relay.example/v1 ", apiKey: " sk-test " };
    expect(modelLookup(form)).toEqual({ baseUrl: "https://relay.example/v1", apiKey: "sk-test" });
    expect(profileSchema.safeParse({ ...form, name: "Relay" }).success).toBe(false);
    expect(profileSchema.safeParse({ ...form, name: "Relay", model: "manual-model" }).success).toBe(true);
  });

  it("only reuses an existing key when it is available and not being cleared", () => {
    const connection = { baseUrl: "https://relay.example/v1", apiKey: " " };
    expect(modelLookup(connection)).toBeUndefined();
    expect(modelLookup(connection, true)).toEqual({ baseUrl: connection.baseUrl, apiKey: undefined });
    expect(modelLookup({ ...connection, clearApiKey: true }, true)).toBeUndefined();
    expect(modelLookup({ ...connection, baseUrl: "ftp://relay.example" }, true)).toBeUndefined();
  });

  it("keeps an empty API key absent so an existing secret is not overwritten", () => {
    const draft = toProfileDraft({
      name: "Relay A",
      baseUrl: "https://relay.example/v1",
      apiKey: " ",
      model: "gpt-5.2-codex",
      reviewModel: " ",
    });

    expect(draft.apiKey).toBeUndefined();
    expect(draft.reviewModel).toBeUndefined();
  });

  it("accepts only HTTP(S) relay endpoints", () => {
    const result = profileSchema.safeParse({
      name: "Relay A",
      baseUrl: "ftp://relay.example/v1",
      apiKey: "",
      model: "gpt-5.2-codex",
      reviewModel: "",
    });

    expect(result.success).toBe(false);
  });
});
