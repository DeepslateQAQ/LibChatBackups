using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace LibChatBackups;

internal sealed class DocumentHandle : SafeHandleZeroOrMinusOneIsInvalid
{
    private DocumentHandle() : base(ownsHandle: true)
    {
    }

    internal DocumentHandle(IntPtr pointer) : base(ownsHandle: true)
    {
        SetHandle(pointer);
    }

    protected override bool ReleaseHandle()
    {
        NativeMethods.lcb_document_free(handle);
        return true;
    }
}

/// <summary>
/// A parsed backup document that owns one native handle. Records, diagnostics
/// and asset chunks are returned as managed value copies; the document itself
/// supports paging, lookup and atomic batch edits. Disposing is idempotent and
/// later native use throws <see cref="BackupException"/> with code
/// <c>handle.closed</c>.
/// </summary>
public sealed class Document : IDisposable
{
    private readonly DocumentHandle _handle;
    private readonly string _format;
    private readonly IReadOnlyList<Diagnostic> _diagnostics;

    internal Document(DocumentHandle handle, string format, Diagnostic[] diagnostics)
    {
        _handle = handle;
        _format = format;
        _diagnostics = ReadOnlyCollections.List(diagnostics);
    }

    /// <summary>Source format ID recorded when the document was parsed.</summary>
    public string Format => _format;

    /// <summary>Diagnostics emitted while parsing, as a value copy.</summary>
    public IReadOnlyList<Diagnostic> Diagnostics => _diagnostics;

    internal DocumentHandle OpenHandle()
    {
        if (_handle.IsClosed || _handle.IsInvalid)
        {
            throw BackupException.HandleClosed("document");
        }

        return _handle;
    }

    /// <summary>Return a source-ordered page of entities of one kind.</summary>
    public IReadOnlyList<Entity> List(string kind, long offset, long limit)
        => Backups.List(this, kind, offset, limit);

    /// <summary>Return one entity by kind and ID.</summary>
    public Entity Get(string kind, string id) => Backups.Get(this, kind, id);

    /// <summary>Read a byte range from the stored content of one asset.</summary>
    public byte[] ReadAsset(string id, long offset, int length)
        => Backups.ReadAsset(this, id, offset, length);

    /// <summary>Apply a batch of edits atomically; an error rolls the batch back.</summary>
    public void Apply(IReadOnlyList<Edit> edits) => Backups.Apply(this, edits);

    /// <summary>Release the native document handle. Safe to call more than once.</summary>
    public void Dispose()
    {
        _handle.Dispose();
        GC.SuppressFinalize(this);
    }
}
