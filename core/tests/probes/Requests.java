import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;

/**
 * Sends the requests of a probe and prints one line for each:
 * {@code METHOD /path -> status body}. Run by run-probe.sh as
 * {@code java Requests.java <base URL> <requests.txt>}, so that a probe needs
 * nothing but the JDK to call the application.
 *
 * <p>A line of requests.txt is {@code METHOD /path [body]}; empty lines and
 * lines that start with {@code #} are skipped.
 */
public class Requests {
    public static void main(String[] args) throws Exception {
        String base = args[0];
        HttpClient client = HttpClient.newBuilder()
                .proxy(HttpClient.Builder.NO_PROXY)
                .connectTimeout(Duration.ofSeconds(10))
                .build();
        for (String line : Files.readAllLines(Path.of(args[1]))) {
            line = line.strip();
            if (line.isEmpty() || line.startsWith("#")) {
                continue;
            }
            String[] parts = line.split("\\s+", 3);
            String method = parts[0];
            String path = parts.length > 1 ? parts[1] : "/";
            HttpRequest.BodyPublisher body = parts.length > 2
                    ? HttpRequest.BodyPublishers.ofString(parts[2])
                    : HttpRequest.BodyPublishers.noBody();
            String outcome;
            try {
                HttpResponse<String> response = client.send(
                        HttpRequest.newBuilder(URI.create(base + path))
                                .timeout(Duration.ofSeconds(40))
                                .method(method, body)
                                .build(),
                        HttpResponse.BodyHandlers.ofString());
                outcome = response.statusCode() + " "
                        + response.body().replace("\r", "").replace("\n", "\\n");
            } catch (Exception e) {
                outcome = "no response (" + e.getClass().getSimpleName() + ")";
            }
            System.out.println(method + " " + path + " -> " + outcome.strip());
        }
    }
}
