import type { Metadata } from "next";
import "./globals.css";

export const metadata: Metadata = {
  title: "Stoneware Studio · Variant demo",
  description: "Reference app for the Variant A/B testing service",
};

export default function RootLayout({ children }: { children: React.ReactNode }) {
  return (
    <html lang="en">
      <body>{children}</body>
    </html>
  );
}
