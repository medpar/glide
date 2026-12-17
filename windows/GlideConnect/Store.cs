using System.Net;
using System.Text.Json;
using System.Text.Json.Serialization.Metadata;

namespace GlideConnect;

/// <summary>
/// The saved PCs and settings, as JSON in %LOCALAPPDATA%\Glide Connect, and this
/// computer's identity key, encrypted for the Windows user.
/// </summary>
public sealed class Store
{
    public static readonly string Folder = TestHook.Out is { } test
        ? Path.Combine(test, "data")
        : Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Glide Connect");

    static string PcsFile => Path.Combine(Folder, "pcs.json");
    static string PrefsFile => Path.Combine(Folder, "settings.json");
    static string IdentityFile => Path.Combine(Folder, "identity");

    public List<Pc> Pcs { get; private set; } = [];
    public Prefs Prefs { get; private set; } = new();

    /// <summary>What the relay last said about each PC (by its 9-digit ID).</summary>
    public Dictionary<string, bool> Online { get; } = [];

    /// <summary>Saved PCs with a session open.</summary>
    public HashSet<string> Active { get; } = [];

    /// <summary>The list of PCs changed.</summary>
    public event Action? Changed;

    /// <summary>The online or connected state of a PC changed.</summary>
    public event Action? StatusChanged;

    public void Load()
    {
        Directory.CreateDirectory(Folder);
        Pcs = Read(PcsFile, Json.Default.ListPc) ?? [];
        Prefs = Read(PrefsFile, Json.Default.Prefs) ?? new();
    }

    /// <summary>A file that can't be read is set aside: the app still starts.</summary>
    static T? Read<T>(string path, JsonTypeInfo<T> info) where T : class
    {
        if (!File.Exists(path)) return null;
        try
        {
            return JsonSerializer.Deserialize(File.ReadAllText(path), info);
        }
        catch (Exception e) when (e is JsonException or IOException or UnauthorizedAccessException)
        {
            Native.Log($"{Path.GetFileName(path)} unreadable, set aside: {e.Message}");
            try { File.Copy(path, path + ".bad", true); } catch (IOException) { }
            return null;
        }
    }

    /// <summary>Written whole and then swapped in, so a crash never leaves half a file.</summary>
    static void Write<T>(string path, T value, JsonTypeInfo<T> info)
    {
        try
        {
            Directory.CreateDirectory(Folder);
            var tmp = path + ".tmp";
            File.WriteAllText(tmp, JsonSerializer.Serialize(value, info));
            File.Move(tmp, path, true);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            Native.Log($"saving {Path.GetFileName(path)}: {e.Message}");
        }
    }

    void SavePcs()
    {
        Write(PcsFile, Pcs, Json.Default.ListPc);
        Changed?.Invoke();
    }

    public void SavePrefs() => Write(PrefsFile, Prefs, Json.Default.Prefs);

    public Pc? Get(string id) => Pcs.Find(p => p.Id == id);

    public void Upsert(Pc pc)
    {
        var i = Pcs.FindIndex(p => p.Id == pc.Id);
        if (i >= 0) Pcs[i] = pc;
        else Pcs.Add(pc);
        SavePcs();
    }

    public void Remove(string id)
    {
        Pcs.RemoveAll(p => p.Id == id);
        SavePcs();
        SetUnlockSecret(id, null);
    }

    static string UnlockFile(string id) => Path.Combine(Folder, $"unlock-{id}");

    public static bool HasUnlockSecret(string id) => File.Exists(UnlockFile(id));

    /// <summary>The PIN or password that signs in to Windows on a PC, encrypted for the Windows user.</summary>
    public static string? UnlockSecret(string id)
    {
        try
        {
            return File.Exists(UnlockFile(id)) ? Native.Take(Native.gn_unprotect(File.ReadAllText(UnlockFile(id)).Trim())) : null;
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    public static void SetUnlockSecret(string id, string? secret)
    {
        try
        {
            if (string.IsNullOrEmpty(secret))
            {
                File.Delete(UnlockFile(id));
            }
            else if (Native.Take(Native.gn_protect(secret)) is { } stored)
            {
                Directory.CreateDirectory(Folder);
                File.WriteAllText(UnlockFile(id), stored);
            }
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            Native.Log($"Windows sign-in not saved: {e.Message}");
        }
    }

    public void Update(string id, Action<Pc> change)
    {
        if (Get(id) is not { } pc) return;
        change(pc);
        SavePcs();
    }

    public void SetOnline(string hostId, bool online)
    {
        if (Online.TryGetValue(hostId, out var was) && was == online) return;
        Online[hostId] = online;
        StatusChanged?.Invoke();
    }

    public void SetActive(string id, bool active)
    {
        if (active ? Active.Add(id) : Active.Remove(id)) StatusChanged?.Invoke();
    }

    string? identity;

    /// <summary>
    /// This computer's key for the PCs (made once). A key that can't be decrypted,
    /// say after the profile moved to another computer, is replaced: the PCs then
    /// ask for their password once.
    /// </summary>
    public string Identity
    {
        get
        {
            if (identity != null) return identity;
            if (File.Exists(IdentityFile))
            {
                identity = Native.Take(Native.gn_unprotect(File.ReadAllText(IdentityFile).Trim()));
                if (identity != null) return identity;
                Native.Log("identity unreadable, making a new one");
            }
            identity = Native.Take(Native.glide_generate_identity()) ?? throw new InvalidOperationException("no identity");
            if (Native.Take(Native.gn_protect(identity)) is { } stored)
            {
                Directory.CreateDirectory(Folder);
                File.WriteAllText(IdentityFile, stored);
            }
            return identity;
        }
    }

    public string Relay =>
        (TestHook.Relay ?? (string.IsNullOrWhiteSpace(Prefs.Relay) ? Native.DefaultRelay : Prefs.Relay.Trim())).TrimEnd('/');

    public static string DefaultComputerName => Dns.GetHostName();

    public string ComputerName => string.IsNullOrWhiteSpace(Prefs.ComputerName) ? DefaultComputerName : Prefs.ComputerName.Trim();
}
