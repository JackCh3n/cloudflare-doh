package main

import (
	"bytes"
	"encoding/base64"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"testing"
	"time"
)

type benchmarkRoundTripper func(*http.Request) (*http.Response, error)

func (f benchmarkRoundTripper) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

type benchmarkResponseWriter struct {
	header http.Header
}

func (w *benchmarkResponseWriter) Header() http.Header         { return w.header }
func (w *benchmarkResponseWriter) Write(p []byte) (int, error) { return len(p), nil }
func (w *benchmarkResponseWriter) WriteHeader(int)             {}

func benchmarkServer(b *testing.B, cacheTTL int) (*server, *http.Request, *benchmarkResponseWriter) {
	b.Helper()
	query := makeQuery(0x1234)
	response := buildResponse(query, 300)
	encoded := base64.RawURLEncoding.EncodeToString(query)
	cfg := Config{
		Mappings:        defaultMappings,
		DefaultUpstream: "cloudflare",
		MaxInFlight:     512,
		MaxConnsPerHost: 64,
		CacheMaxTTL:     cacheTTL,
		CacheEntries:    100,
		CBThreshold:     5,
		CBCooldown:      time.Second,
		Failover:        []string{"google", "adguard"},
		ReadTimeoutSec:  20,
		WriteTimeoutSec: 60,
	}
	s := newServer(cfg)
	header := make(http.Header)
	header.Set("Content-Type", "application/dns-message")
	header.Set("Content-Length", strconv.Itoa(len(response)))
	s.client = &http.Client{Transport: benchmarkRoundTripper(func(r *http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode:    http.StatusOK,
			Status:        "200 OK",
			Proto:         "HTTP/1.1",
			ProtoMajor:    1,
			ProtoMinor:    1,
			Header:        header,
			Body:          io.NopCloser(bytes.NewReader(response)),
			ContentLength: int64(len(response)),
			Request:       r,
		}, nil
	})}
	req := httptest.NewRequest(http.MethodGet, "https://doh.example.com/cloudflare/dns-query?dns="+encoded, nil)
	req.Header.Set("Accept", "application/dns-message")
	w := &benchmarkResponseWriter{header: make(http.Header)}
	if cacheTTL > 0 {
		s.ServeHTTP(w, req)
		clear(w.header)
	}
	return s, req, w
}

func BenchmarkServeHTTPUpstreamMiss(b *testing.B) {
	s, req, w := benchmarkServer(b, 0)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		clear(w.header)
		s.ServeHTTP(w, req)
	}
}

func BenchmarkServeHTTPCacheHit(b *testing.B) {
	s, req, w := benchmarkServer(b, 300)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		clear(w.header)
		s.ServeHTTP(w, req)
	}
}
