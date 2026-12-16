using Microsoft.Win32.SafeHandles;

namespace LibChatBackups;

internal sealed class PlanHandle : SafeHandleZeroOrMinusOneIsInvalid
{
    private PlanHandle() : base(ownsHandle: true)
    {
    }

    internal PlanHandle(IntPtr pointer) : base(ownsHandle: true)
    {
        SetHandle(pointer);
    }

    protected override bool ReleaseHandle()
    {
        NativeMethods.lcb_plan_free(handle);
        return true;
    }
}

/// <summary>
/// A frozen write preview that owns one native handle. The preview is
/// independent of later edits to the source document. Disposing is idempotent
/// and later use throws <see cref="BackupException"/> with code
/// <c>handle.closed</c>.
/// </summary>
public sealed class Plan : IDisposable
{
    private readonly PlanHandle _handle;
    private readonly string _format;
    private readonly IReadOnlyDictionary<string, long> _counts;
    private readonly IReadOnlyList<Diagnostic> _diagnostics;

    internal Plan(
        PlanHandle handle, string format, IReadOnlyDictionary<string, long> counts,
        Diagnostic[] diagnostics)
    {
        _handle = handle;
        _format = format;
        _counts = counts;
        _diagnostics = ReadOnlyCollections.List(diagnostics);
    }

    /// <summary>Target format ID of the planned write.</summary>
    public string Format => _format;

    /// <summary>Projected entity counts keyed by entity kind.</summary>
    public IReadOnlyDictionary<string, long> Counts => _counts;

    /// <summary>Diagnostics of the planned projection, as a value copy.</summary>
    public IReadOnlyList<Diagnostic> Diagnostics => _diagnostics;

    internal PlanHandle OpenHandle()
    {
        if (_handle.IsClosed || _handle.IsInvalid)
        {
            throw BackupException.HandleClosed("plan");
        }

        return _handle;
    }

    /// <summary>Release the native plan handle. Safe to call more than once.</summary>
    public void Dispose()
    {
        _handle.Dispose();
        GC.SuppressFinalize(this);
    }
}
