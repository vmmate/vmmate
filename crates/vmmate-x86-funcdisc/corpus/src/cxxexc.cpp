// cxxexc.cpp: C++ exceptions (throw/catch/rethrow, destructors -> unwind/cleanup code,
// funclets on clang), virtual methods and vtables, multiple inheritance (this-adjusting
// thunks), pure virtuals, templates, lambdas through std::function, noreturn throw-only
// helpers, tail calls, a dense switch inside a method.
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <memory>
#include <stdexcept>
#include <string>
#include <vector>
#include <algorithm>
#include "common.h"

static uint32_t g_hash = 0;
static void note(uint32_t v) { g_hash = mix32(g_hash, v); }

struct CorpusError : std::runtime_error {
    int code;
    CorpusError(const char *m, int c) : std::runtime_error(m), code(c) {}
};

[[noreturn]] NOINLINE void throw_corpus(int code)
{
    throw CorpusError("corpus error", code);
}

[[noreturn]] NOINLINE static void throw_range(size_t i)
{
    throw std::out_of_range("index " + std::to_string(i));
}

struct Guard {
    uint32_t tag;
    explicit Guard(uint32_t t) : tag(t) { note(0x1000 + t); }
    ~Guard() { note(0x2000 + tag); }
};

class Shape {
public:
    virtual ~Shape() { note(1); }
    virtual double area() const = 0;
    virtual const char *name() const { return "shape"; }
    virtual int kind() const = 0;
};

class Circle : public Shape {
    double r;
public:
    explicit Circle(double rr) : r(rr) {}
    ~Circle() override { note(2); }
    double area() const override { return 3.14159 * r * r; }
    const char *name() const override { return "circle"; }
    int kind() const override { return 1; }
};

class Rect : public Shape {
protected:
    double w, h;
public:
    Rect(double ww, double hh) : w(ww), h(hh) {}
    double area() const override { return w * h; }
    const char *name() const override { return "rect"; }
    int kind() const override { return 2; }
};

class Square final : public Rect {
public:
    explicit Square(double s) : Rect(s, s) {}
    const char *name() const override { return "square"; }
    int kind() const override { return 3; }
};

struct Printable {
    virtual ~Printable() = default;
    virtual uint32_t digest() const = 0;
};

struct Serializable {
    virtual ~Serializable() = default;
    virtual size_t serialize(char *out, size_t n) const = 0;
};

// Multiple inheritance: calls through Serializable* go through this-adjusting thunks.
class Record : public Printable, public Serializable {
    std::string key;
    int value;
public:
    Record(std::string k, int v) : key(std::move(k)), value(v) {}
    uint32_t digest() const override
    {
        uint32_t h = (uint32_t)value;
        for (char c : key)
            h = mix32(h, (unsigned char)c);
        return h;
    }
    size_t serialize(char *out, size_t n) const override
    {
        int w = std::snprintf(out, n, "%s=%d", key.c_str(), value);
        if (w < 0)
            throw_corpus(-1);
        return (size_t)w;
    }
};

template <typename T>
class Ring {
    std::vector<T> buf;
    size_t head = 0;
public:
    explicit Ring(size_t n) : buf(n) {}
    void push(const T &v) { buf[head++ % buf.size()] = v; }
    const T &at(size_t i) const
    {
        if (i >= buf.size())
            throw_range(i);
        return buf[i];
    }
    template <typename F>
    T fold(T init, F f) const
    {
        for (const T &v : buf)
            init = f(init, v);
        return init;
    }
};

NOINLINE static int risky(int x)
{
    Guard g((uint32_t)x);
    if (x % 5 == 0)
        throw_corpus(x);
    if (x % 7 == 0)
        throw std::logic_error("seven");
    return x * 2;
}

NOINLINE int catch_some(int x)
{
    try {
        Guard g(100);
        return risky(x);
    } catch (const CorpusError &e) {
        note(0x3000 + (uint32_t)e.code);
        return -e.code;
    } catch (const std::exception &e) {
        note((uint32_t)std::strlen(e.what()));
        return -1;
    }
}

NOINLINE int rethrow_layer(int x)
{
    Guard g(200);
    try {
        return risky(x);
    } catch (...) {
        note(0x4000);
        throw;
    }
}

NOINLINE int nested_try(int x)
{
    int r = 0;
    try {
        try {
            r = rethrow_layer(x);
        } catch (const std::logic_error &) {
            r = -7;
            throw_corpus(77);
        }
    } catch (const CorpusError &e) {
        r += e.code;
    }
    return r;
}

// Function-try-block on a constructor.
struct Fragile {
    std::unique_ptr<int[]> data;
    explicit Fragile(int n)
    try : data(new int[(size_t)n]) {
        if (n > 1000)
            throw_corpus(n);
        for (int i = 0; i < n; i++)
            data[(size_t)i] = i;
    } catch (...) {
        note(0x5000);
    }
};

NOINLINE int noexcept_path(int x) noexcept
{
    return x > 0 ? x - 1 : 0;
}

// Tail call through a virtual (sibling call at -O2).
NOINLINE double area_of(const Shape &s) { return s.area(); }

NOINLINE int shape_code(const Shape &s)
{
    switch (s.kind()) {
    case 0: return 10;
    case 1: return 21;
    case 2: return 32;
    case 3: return 43;
    case 4: return 54;
    case 5: return 65;
    case 6: return 76;
    case 7: return 87;
    default: return 0;
    }
}

static std::vector<std::unique_ptr<Shape>> make_shapes(int n)
{
    std::vector<std::unique_ptr<Shape>> v;
    for (int i = 0; i < n; i++) {
        switch (i % 3) {
        case 0: v.emplace_back(new Circle(i + 1)); break;
        case 1: v.emplace_back(new Rect(i, i + 2)); break;
        default: v.emplace_back(new Square(i)); break;
        }
    }
    return v;
}

int main(int argc, char **)
{
    for (int i = 1; i < 16; i++)
        note((uint32_t)catch_some(i * argc));
    for (int i = 1; i < 10; i++) {
        try {
            note((uint32_t)nested_try(i));
        } catch (...) {
            note(0x6000);
        }
    }
    {
        Fragile ok(10);
        note((uint32_t)ok.data[3]);
    }
    try {
        Fragile bad(5000);
    } catch (const CorpusError &e) {
        note((uint32_t)e.code);
    }
    auto shapes = make_shapes(9 + argc);
    double total = 0;
    for (auto &s : shapes) {
        total += area_of(*s);
        note((uint32_t)shape_code(*s));
        note((uint32_t)std::strlen(s->name()));
    }
    std::sort(shapes.begin(), shapes.end(),
              [](const std::unique_ptr<Shape> &a, const std::unique_ptr<Shape> &b) { return a->area() < b->area(); });
    note((uint32_t)shapes.front()->kind());
    note((uint32_t)total);

    std::vector<std::unique_ptr<Serializable>> recs;
    recs.emplace_back(new Record("alpha", 1));
    recs.emplace_back(new Record("beta", 22));
    char buf[64];
    for (auto &r : recs)
        note((uint32_t)r->serialize(buf, sizeof buf));
    Record rec("gamma", 333);
    const Printable &pr = rec;
    note(pr.digest());

    Ring<int> ring(8);
    for (int i = 0; i < 20; i++)
        ring.push(i * argc);
    std::function<int(int, int)> f = [argc](int a, int b) { return a + b * argc; };
    note((uint32_t)ring.fold(0, f));
    try {
        note((uint32_t)ring.at(100));
    } catch (const std::out_of_range &e) {
        note((uint32_t)std::strlen(e.what()));
    }
    note((uint32_t)noexcept_path(argc));
    std::printf("cxxexc %08x\n", g_hash);
    return 0;
}
