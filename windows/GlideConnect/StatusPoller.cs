using System.Text.Json;
using Microsoft.UI.Dispatching;

namespace GlideConnect;

/// <summary>Asks the relay every 20 s which saved PCs are online, as the Mac app does.</summary>
static class StatusPoller
{
    static readonly HttpClient http = new() { Timeout = TimeSpan.FromSeconds(8) };
    static DispatcherQueueTimer? timer;

    public static void Start()
    {
        http.DefaultRequestHeaders.UserAgent.ParseAdd($"GlideConnect/{Native.Version}");
        timer = DispatcherQueue.GetForCurrentThread().CreateTimer();
        timer.Interval = TimeSpan.FromSeconds(20);
        timer.Tick += (_, _) => Refresh();
        timer.Start();
        Refresh();
    }

    public static async void Refresh()
    {
        var relay = App.Store.Relay;
        var ids = App.Store.Pcs.Select(p => p.HostId).Where(Pc.ValidId).Distinct().ToList();
        await Task.WhenAll(ids.Select(async id =>
        {
            if (await Online(relay, id) is bool online) App.Store.SetOnline(id, online);
        }));
    }

    static async Task<bool?> Online(string relay, string id)
    {
        try
        {
            using var doc = JsonDocument.Parse(await http.GetStringAsync($"{relay}/v1/h/{id}/status"));
            if (doc.RootElement.TryGetProperty("online", out var v) && (v.ValueKind == JsonValueKind.True || v.ValueKind == JsonValueKind.False))
                return v.GetBoolean();
            return null;
        }
        catch (Exception e) when (e is HttpRequestException or TaskCanceledException or JsonException or UriFormatException or InvalidOperationException)
        {
            return null;
        }
    }
}
