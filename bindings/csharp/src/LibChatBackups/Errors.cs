using System.Collections.ObjectModel;
using System.Text.Json;

namespace LibChatBackups;

/// <summary>
/// Error raised by the native library. <see cref="Code"/> and
/// <see cref="Diagnostics"/> match the shared codec error contract; using a
/// closed document or plan reports <c>handle.closed</c>.
/// </summary>
public sealed class BackupException : Exception
{
    internal BackupException(string code, string message, IReadOnlyList<Diagnostic>? diagnostics = null)
        : base(message)
    {
        Code = code;
        Diagnostics = diagnostics ?? Array.Empty<Diagnostic>();
    }

    /// <summary>Stable machine-readable error code.</summary>
    public string Code { get; }

    /// <summary>Diagnostics attached to the failure, including strict losses.</summary>
    public IReadOnlyList<Diagnostic> Diagnostics { get; }

    internal static BackupException HandleClosed(string kind)
        => new("handle.closed", $"The {kind} handle has been closed.");

    /// <summary>Decode the error JSON copied from <c>lcb_last_error_json</c>.</summary>
    internal static BackupException FromWire(string json)
    {
        if (!string.IsNullOrEmpty(json))
        {
            try
            {
                using var document = JsonDocument.Parse(json);
                var root = document.RootElement;
                if (root.ValueKind == JsonValueKind.Object)
                {
                    var code = JsonWire.OptionalString(root, "code") ?? "internal.error";
                    var message = JsonWire.OptionalString(root, "message")
                        ?? "The native library reported an error.";
                    Diagnostic[] diagnostics;
                    if (root.TryGetProperty("diagnostics", out var value)
                        && value.ValueKind == JsonValueKind.Array)
                    {
                        diagnostics = JsonWire.Diagnostics(root, "diagnostics");
                    }
                    else
                    {
                        diagnostics = Array.Empty<Diagnostic>();
                    }

                    return new BackupException(
                        code,
                        message,
                        diagnostics.Length == 0
                            ? Array.Empty<Diagnostic>()
                            : new ReadOnlyCollection<Diagnostic>(diagnostics));
                }
            }
            catch (JsonException)
            {
                // Fall through to the generic error.
            }
        }

        return new BackupException(
            "internal.error",
            "The native library reported an error that could not be decoded.");
    }
}
