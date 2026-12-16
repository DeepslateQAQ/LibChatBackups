using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;

namespace LibChatBackups;

/// <summary>Owned or borrowed native buffer handle from the C ABI.</summary>
[StructLayout(LayoutKind.Sequential)]
internal struct LcbBytes
{
    public IntPtr Ptr;
    public nuint Len;
}

/// <summary>
/// Raw P/Invoke declarations, native library lookup and marshaling helpers for
/// <c>lcb_ffi</c>.
/// </summary>
internal static class NativeMethods
{
    internal const string LibraryName = "lcb_ffi";
    internal const uint RequiredAbiVersion = 1;
    internal const int StatusOk = 0;

    private static readonly object Gate = new();
    private static bool _initialized;
    private static IntPtr _module;

    /// <summary>
    /// Load the native library once and verify the ABI version before the
    /// first business call. Throws a clear exception when the library is
    /// missing or reports an incompatible ABI version.
    /// </summary>
    internal static void EnsureInitialized()
    {
        if (Volatile.Read(ref _initialized))
        {
            return;
        }

        lock (Gate)
        {
            if (_initialized)
            {
                return;
            }

            Initialize();
            Volatile.Write(ref _initialized, true);
        }
    }

    private static void Initialize()
    {
        var fileName = NativeFileName();
        var module = IntPtr.Zero;
        foreach (var candidate in CandidatePaths(fileName))
        {
            if (File.Exists(candidate) && NativeLibrary.TryLoad(candidate, out module))
            {
                break;
            }
        }

        if (module == IntPtr.Zero
            && NativeLibrary.TryLoad(fileName, typeof(NativeMethods).Assembly,
                DllImportSearchPath.AssemblyDirectory | DllImportSearchPath.SafeDirectories, out module))
        {
            // Loaded through the runtime's native search paths.
        }

        if (module == IntPtr.Zero && NativeLibrary.TryLoad(LibraryName, out module))
        {
            // Loaded from the system library path.
        }

        if (module == IntPtr.Zero)
        {
            throw new DllNotFoundException(
                $"Unable to load the LibChatBackups native library ({fileName}). " +
                "Place it next to the assembly, install the package for this platform, " +
                "or point LCB_LIBRARY_DIR at the directory containing it.");
        }

        _module = module;
        NativeLibrary.SetDllImportResolver(typeof(NativeMethods).Assembly, Resolve);

        var version = lcb_abi_version();
        if (version != RequiredAbiVersion)
        {
            throw new InvalidOperationException(
                $"Unsupported LibChatBackups native ABI version {version}; " +
                $"this assembly requires ABI version {RequiredAbiVersion}.");
        }
    }

    private static IntPtr Resolve(string libraryName, Assembly assembly, DllImportSearchPath? searchPath)
        => libraryName == LibraryName ? _module : IntPtr.Zero;

    private static string NativeFileName()
    {
        if (OperatingSystem.IsWindows())
        {
            return "lcb_ffi.dll";
        }

        if (OperatingSystem.IsMacOS())
        {
            return "liblcb_ffi.dylib";
        }

        return "liblcb_ffi.so";
    }

    private static IEnumerable<string> CandidatePaths(string fileName)
    {
        var baseDirectory = AppContext.BaseDirectory;
        var libraryDirectory = Environment.GetEnvironmentVariable("LCB_LIBRARY_DIR");
        if (!string.IsNullOrEmpty(libraryDirectory))
        {
            yield return Path.Combine(libraryDirectory, fileName);
        }

        yield return Path.Combine(baseDirectory, fileName);

        var rid = RuntimeInformation.RuntimeIdentifier;
        if (!string.IsNullOrEmpty(rid))
        {
            yield return Path.Combine(baseDirectory, "runtimes", rid, "native", fileName);
        }
    }

    // ------------------------------------------------------------------
    // ABI lifecycle
    // ------------------------------------------------------------------

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern uint lcb_abi_version();

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern void lcb_document_free(IntPtr document);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern void lcb_plan_free(IntPtr plan);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern void lcb_bytes_free(LcbBytes bytes);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern LcbBytes lcb_last_error_json();

    // ------------------------------------------------------------------
    // Operations
    // ------------------------------------------------------------------

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_formats(out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_detect(
        LcbBytes inputJson, [In] LcbBytes[]? buffers, nuint count, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_parse(
        LcbBytes inputJson, [In] LcbBytes[]? buffers, nuint count, LcbBytes optionsJson,
        out IntPtr outDocument, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_prepare(
        IntPtr document, IntPtr baseDocument, LcbBytes optionsJson,
        out IntPtr outPlan, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_write(
        IntPtr plan, LcbBytes outputJson, out LcbBytes outBytes, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_convert(
        LcbBytes inputJson, [In] LcbBytes[]? buffers, nuint count, LcbBytes parseOptionsJson,
        IntPtr baseDocument, LcbBytes writeOptionsJson, LcbBytes outputJson,
        out LcbBytes outBytes, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_list(
        IntPtr document, LcbBytes kindJson, nuint offset, nuint limit, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_get(
        IntPtr document, LcbBytes kindJson, LcbBytes idJson, out LcbBytes outJson);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_read_asset(
        IntPtr document, LcbBytes idJson, ulong offset, nuint length, out LcbBytes outBytes);

    [DllImport(LibraryName, CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
    internal static extern int lcb_apply(
        IntPtr document, LcbBytes editsJson, [In] LcbBytes[]? buffers, nuint count);

    // ------------------------------------------------------------------
    // Output helpers
    // ------------------------------------------------------------------

    /// <summary>Copy an owned native buffer into a managed array and free it.</summary>
    internal static byte[] TakeOwnedBytes(LcbBytes bytes)
    {
        try
        {
            if (bytes.Ptr == IntPtr.Zero || bytes.Len == 0)
            {
                return Array.Empty<byte>();
            }

            if (bytes.Len > (nuint)int.MaxValue)
            {
                throw new InvalidOperationException(
                    "The native library returned a buffer larger than the managed array limit.");
            }

            var result = new byte[(int)bytes.Len];
            Marshal.Copy(bytes.Ptr, result, 0, result.Length);
            return result;
        }
        finally
        {
            FreeIfPresent(bytes);
        }
    }

    /// <summary>Copy an owned UTF-8 JSON native buffer into a string and free it.</summary>
    internal static string TakeOwnedJson(LcbBytes bytes)
    {
        try
        {
            return CopyBorrowedJson(bytes);
        }
        finally
        {
            FreeIfPresent(bytes);
        }
    }

    private static void FreeIfPresent(LcbBytes bytes)
    {
        if (bytes.Ptr != IntPtr.Zero || bytes.Len != 0)
        {
            lcb_bytes_free(bytes);
        }
    }

    /// <summary>Copy a borrowed UTF-8 native buffer immediately.</summary>
    internal static string CopyBorrowedJson(LcbBytes bytes)
    {
        if (bytes.Ptr == IntPtr.Zero || bytes.Len == 0)
        {
            return string.Empty;
        }

        if (bytes.Len > (nuint)int.MaxValue)
        {
            throw new InvalidOperationException(
                "The native library returned a payload larger than the managed string limit.");
        }

        return Marshal.PtrToStringUTF8(bytes.Ptr, (int)bytes.Len) ?? string.Empty;
    }

    /// <summary>Copy the thread-local error JSON before any further native call.</summary>
    internal static string TakeLastError()
    {
        return CopyBorrowedJson(lcb_last_error_json());
    }
}

/// <summary>Pins a managed byte array for the duration of a native call.</summary>
internal sealed class PinnedBytes : IDisposable
{
    private GCHandle _handle;
    private bool _pinned;

    internal PinnedBytes(byte[] bytes)
    {
        ArgumentNullException.ThrowIfNull(bytes);
        if (bytes.Length == 0)
        {
            Value = default;
            return;
        }

        _handle = GCHandle.Alloc(bytes, GCHandleType.Pinned);
        _pinned = true;
        Value = new LcbBytes { Ptr = _handle.AddrOfPinnedObject(), Len = (nuint)bytes.Length };
    }

    internal LcbBytes Value { get; }

    public void Dispose()
    {
        if (_pinned)
        {
            _handle.Free();
            _pinned = false;
        }
    }
}

/// <summary>
/// Pins the native input buffers of one call and exposes the array of
/// <see cref="LcbBytes"/> descriptors passed to the C ABI.
/// </summary>
internal sealed class NativeBuffers : IDisposable
{
    private readonly PinnedBytes[] _pins;

    internal NativeBuffers(byte[][] buffers)
    {
        if (buffers.Length == 0)
        {
            _pins = Array.Empty<PinnedBytes>();
            Descriptors = null;
            return;
        }

        _pins = new PinnedBytes[buffers.Length];
        var descriptors = new LcbBytes[buffers.Length];
        for (var i = 0; i < buffers.Length; i++)
        {
            var pin = new PinnedBytes(buffers[i]);
            _pins[i] = pin;
            descriptors[i] = pin.Value;
        }

        Descriptors = descriptors;
    }

    internal LcbBytes[]? Descriptors { get; }

    internal nuint Count => (nuint)_pins.Length;

    public void Dispose()
    {
        foreach (var pin in _pins)
        {
            pin.Dispose();
        }
    }
}

/// <summary>Encodes a string as UTF-8 bytes for a native JSON argument.</summary>
internal static class Utf8
{
    internal static byte[] JsonString(string value)
    {
        // System.Text.Json escapes quotes, backslashes and control characters.
        return System.Text.Json.JsonSerializer.SerializeToUtf8Bytes(value);
    }

    internal static byte[] Bytes(string value) => Encoding.UTF8.GetBytes(value);
}
