// A C++ program against the host's libstdc++/libgcc_s/glibc: iostreams, containers,
// exceptions (unwinding through shared objects), static constructors, virtual calls.
#include <iostream>
#include <map>
#include <memory>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

struct Shape { virtual ~Shape() = default; virtual double area() const = 0; virtual std::string name() const = 0; };
struct Square : Shape { double s; explicit Square(double s) : s(s) {} double area() const override { return s * s; } std::string name() const override { return "square"; } };
struct Rect : Shape { double w, h; Rect(double w, double h) : w(w), h(h) {} double area() const override { return w * h; } std::string name() const override { return "rect"; } };

static std::string boot_msg = std::string("static") + " init";

static int thrower(int n) {
    if (n == 0) throw std::runtime_error("boom from depth");
    return thrower(n - 1) + 1;
}

int main() {
    std::cout << "c++ " << boot_msg << std::endl;
    std::vector<std::unique_ptr<Shape>> v;
    v.push_back(std::make_unique<Square>(3));
    v.push_back(std::make_unique<Rect>(2, 5));
    double total = 0;
    for (auto &s : v) total += s->area();
    std::cout << "shapes " << v[0]->name() << "," << v[1]->name() << " total=" << total << "\n";
    std::map<std::string, int> m{{"b", 2}, {"a", 1}, {"c", 3}};
    std::ostringstream os;
    for (auto &[k, val] : m) os << k << val;
    std::cout << "map " << os.str() << "\n";
    try {
        thrower(5);
    } catch (const std::exception &e) {
        std::cout << "caught: " << e.what() << "\n";
    }
    try {
        (void)std::vector<int>().at(3);
    } catch (const std::out_of_range &) {
        std::cout << "out_of_range ok\n";
    }
    return 0;
}
